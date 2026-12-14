use crate::{
    args::ProveArgs,
    bindings::{
        AnchorStateRegistry::AnchorStateRegistryInstance, IDisputeGame::IDisputeGameInstance,
        IDisputeGameFactory::IDisputeGameFactoryInstance, InitiatedWithdrawal,
        OptimismPortal::OptimismPortalInstance, OutputRootProof, ProveWithdrawal,
    },
    clients, storage,
    types::{ProvenOutcome, StepError, StepOutcome, StepStage, WaitingOutcome, WaitingReason},
};
use alloy_consensus::BlockHeader;
use alloy_eips::{BlockId, BlockNumberOrTag};
use alloy_network::ReceiptResponse;
use alloy_primitives::{Address, B256, Bytes, U256, address, keccak256, ruint::FromUintError};
use alloy_provider::Provider;
use alloy_sol_types::SolValue;
use eyre::eyre::{OptionExt, WrapErr, ensure, eyre};

/// OP Stack permissioned fault dispute game.
const PERMISSIONED_GAME_TYPE: u32 = 1;
/// Address of the `L2ToL1MessagePasser` contract on L2.
const L2_TO_L1_MESSAGE_PASSER: Address = address!("4200000000000000000000000000000000000016");

/// Run the `prove` command.
pub async fn run(args: &ProveArgs) -> Result<StepOutcome, StepError> {
    args.validate()?;
    let l1_provider = clients::l1_provider(
        args.l1_args.l1_private_key.as_deref(),
        args.l1_args.l1_aws_kms_key_id.as_deref(),
        &args.l1_args.l1_rpc_endpoint,
    )
    .await?;
    let l2_provider = clients::l2_read_provider(&args.l2_rpc_endpoint)?;
    run_with(args, &l1_provider, &l2_provider).await
}

/// Prove a withdrawal using pre-built L1 and L2 providers.
pub async fn run_with<L1, L2>(
    args: &ProveArgs,
    l1_provider: &L1,
    l2_provider: &L2,
) -> Result<StepOutcome, StepError>
where
    L1: Provider,
    L2: Provider,
{
    // read InitiatedWithdrawal data (local path or s3://bucket/key)
    let initiated_withdrawal: InitiatedWithdrawal = storage::read_json(&args.initiated).await?;
    // wait for a covering permissioned dispute game with l2SequenceNumber >= initiated_withdrawal.l2_block
    let Some((game_index, game_addr, game_l2_block)) = check_permissioned_game(
        l1_provider,
        args.dispute_game_factory,
        args.optimism_portal,
        initiated_withdrawal.l2_block,
    )
    .await?
    else {
        return Ok(StepOutcome::Waiting(WaitingOutcome {
            withdrawal_hash: initiated_withdrawal.hash,
            stage: StepStage::Prove,
            waiting_reason: WaitingReason::CoveringGameUnavailable {
                withdrawal_l2_block: initiated_withdrawal.l2_block,
            },
        }));
    };
    // get the output root proof and the withdrawal proof
    let (output_root_proof, withdrawal_proof) =
        build_withdrawal_proof(l2_provider, game_l2_block, initiated_withdrawal.hash).await?;
    // send the OptimismPortal::proveWithdrawalTransaction
    let optimism_portal = OptimismPortalInstance::new(args.optimism_portal, l1_provider);
    let pending_tx = optimism_portal
        .proveWithdrawalTransaction(
            initiated_withdrawal.transaction.clone(),
            U256::from(game_index),
            output_root_proof,
            withdrawal_proof,
        )
        .send()
        .await
        .map_err(|err| StepError::Generic(err.into()))?;
    let tx_hash = *pending_tx.tx_hash();
    let receipt =
        crate::rpc::receipt_with_deadline(tx_hash, StepStage::Prove, pending_tx.get_receipt())
            .await?;
    if !receipt.status() {
        return Err(StepError::Generic(eyre!(
            "ProveWithdrawalTransaction tx has not succeeded. Tx hash: {}",
            receipt.transaction_hash()
        )));
    }
    let proven_at = proven_at_from_receipt(l1_provider, &receipt).await?;
    let withdrawal_hash = initiated_withdrawal.hash;
    let withdrawal_l2_block = initiated_withdrawal.l2_block;
    let prove_withdrawal = prove_withdrawal(
        initiated_withdrawal,
        game_index,
        game_addr,
        game_l2_block,
        proven_at,
    );
    let handoff =
        serde_json::to_value(&prove_withdrawal).map_err(|err| StepError::Generic(err.into()))?;
    storage::write_json(&args.proven, &handoff)
        .await
        .map_err(|err| StepError::PersistenceAfterTransaction {
            transaction_hash: receipt.transaction_hash(),
            stage: StepStage::Prove,
            handoff: Box::new(handoff),
            source: err,
        })?;
    Ok(StepOutcome::Proven(ProvenOutcome {
        tx_hash: receipt.transaction_hash(),
        withdrawal_hash,
        withdrawal_l2_block,
    }))
}

fn prove_withdrawal(
    initiated_withdrawal: InitiatedWithdrawal,
    game_index: u64,
    game_addr: Address,
    game_l2_block: u64,
    proven_at: u64,
) -> ProveWithdrawal {
    ProveWithdrawal {
        transaction: initiated_withdrawal.transaction,
        hash: initiated_withdrawal.hash,
        game_index,
        game_l2_block,
        game_addr,
        proven_at,
    }
}

async fn proven_at_from_receipt<P: Provider>(
    provider: &P,
    receipt: &impl ReceiptResponse,
) -> Result<u64, StepError> {
    let block_number = receipt
        .block_number()
        .ok_or_eyre("prove receipt missing L1 block number")
        .map_err(StepError::Generic)?;
    let block = provider
        .get_block(BlockId::number(block_number))
        .await
        .map_err(|err| StepError::Generic(err.into()))?
        .ok_or_eyre("prove L1 block not found")
        .map_err(StepError::Generic)?;
    Ok(block.header.timestamp())
}

async fn check_permissioned_game<P>(
    provider: &P,
    factory_address: Address,
    portal_address: Address,
    min_l2_block: u64,
) -> Result<Option<(u64, Address, u64)>, StepError>
where
    P: Provider,
{
    let portal = OptimismPortalInstance::new(portal_address, provider);
    if portal
        .disputeGameFactory()
        .call()
        .await
        .wrap_err("reading Portal factory")?
        != factory_address
    {
        return Err(StepError::InvalidState {
            stage: StepStage::Prove,
            message: "configured dispute game factory does not match the Portal",
        });
    }
    let registry = AnchorStateRegistryInstance::new(
        portal
            .anchorStateRegistry()
            .call()
            .await
            .wrap_err("reading Portal registry")?,
        provider,
    );
    let factory = IDisputeGameFactoryInstance::new(factory_address, provider);
    // iterate over the last 100 games
    let game_count: u64 = factory
        .gameCount()
        .call()
        .await
        .map_err(|err| StepError::Generic(err.into()))?
        .try_into()
        .map_err(|err: FromUintError<u64>| StepError::Generic(err.into()))?;
    let game_count_sub_100 = game_count.saturating_sub(100);
    for index in game_count_sub_100..game_count {
        let entry = factory
            .gameAtIndex(U256::from(index))
            .call()
            .await
            .map_err(|err| StepError::Generic(err.into()))?;
        if entry.gameType != PERMISSIONED_GAME_TYPE {
            continue;
        }
        let game = IDisputeGameInstance::new(entry.proxy, provider);
        let l2_block: u64 = game
            .l2SequenceNumber()
            .call()
            .await
            .map_err(|err| StepError::Generic(err.into()))?
            .try_into()
            .map_err(|err: FromUintError<u64>| StepError::Generic(err.into()))?;
        // The Portal also checks eligibility at creation, retirement, and challenge outcome.
        if l2_block < min_l2_block
            || !registry
                .isGameProper(entry.proxy)
                .call()
                .await
                .wrap_err("checking game eligibility")?
            || !registry
                .isGameRespected(entry.proxy)
                .call()
                .await
                .wrap_err("checking game type at creation")?
        {
            continue;
        }
        match game.status().call().await.wrap_err("reading game status")? {
            0 | 2 => return Ok(Some((index, entry.proxy, l2_block))),
            1 => continue, // Challenger won.
            _ => {
                return Err(StepError::InvalidState {
                    stage: StepStage::Prove,
                    message: "unrecognized dispute game status",
                });
            }
        }
    }
    Ok(None)
}

async fn build_withdrawal_proof<P>(
    l2_provider: P,
    game_l2_block: u64,
    withdrawal_hash: B256,
) -> eyre::Result<(OutputRootProof, Vec<Bytes>)>
where
    P: Provider,
{
    let block = l2_provider
        .get_block_by_number(BlockNumberOrTag::Number(game_l2_block))
        .await?
        .ok_or_eyre("withdrawal output block missing from L2")?;
    let storage_key = keccak256((withdrawal_hash, U256::ZERO).abi_encode_params());
    let account_proof = l2_provider
        .get_proof(L2_TO_L1_MESSAGE_PASSER, vec![storage_key])
        .block_id(BlockId::Number(BlockNumberOrTag::Number(game_l2_block)))
        .await?;
    let storage_proof = account_proof
        .storage_proof
        .first()
        .ok_or_eyre("eth_getProof returned no withdrawal storage proof")?;
    ensure!(
        storage_proof.value == U256::from(1),
        "withdrawal is absent from the message passer"
    );

    Ok((
        OutputRootProof {
            version: B256::ZERO,
            stateRoot: block.header.state_root(),
            messagePasserStorageRoot: account_proof.storage_hash,
            latestBlockhash: block.header.hash,
        },
        storage_proof.proof.clone(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_provider::{ProviderBuilder, mock::Asserter};

    #[tokio::test]
    async fn selects_only_a_covering_permissioned_game_accepted_by_the_portal() {
        let rpc = Asserter::new();
        let provider = ProviderBuilder::new().connect_mocked_client(rpc.clone());
        let factory = Address::repeat_byte(1);
        let portal = Address::repeat_byte(2);
        let game = Address::repeat_byte(3);
        let reply = |bytes| rpc.push_success(&Bytes::from(bytes));
        reply(factory.abi_encode());
        reply(Address::repeat_byte(4).abi_encode());
        reply(U256::from(6).abi_encode());
        reply((0u32, 1u64, game).abi_encode());
        let permissioned = |height: u64| {
            reply((PERMISSIONED_GAME_TYPE, 1u64, game).abi_encode());
            reply(U256::from(height).abi_encode());
        };
        permissioned(99); // Does not cover the withdrawal.
        permissioned(100);
        reply(false.abi_encode()); // Improper.
        permissioned(101);
        reply(true.abi_encode());
        reply(false.abi_encode()); // Unrespected at creation.
        permissioned(102);
        reply(true.abi_encode());
        reply(true.abi_encode());
        reply(U256::from(1).abi_encode()); // Challenger won.
        permissioned(103);
        reply(true.abi_encode());
        reply(true.abi_encode());
        reply(U256::ZERO.abi_encode()); // In progress.
        assert_eq!(
            check_permissioned_game(&provider, factory, portal, 100)
                .await
                .unwrap(),
            Some((5, game, 103))
        );
    }
}
