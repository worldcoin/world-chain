use std::time::Duration;

use alloy_network::EthereumWallet;
use alloy_primitives::U256;
use alloy_provider::{ProviderBuilder, ext::AnvilApi};
use alloy_signer_local::PrivateKeySigner;
use eyre::eyre::{OptionExt, ensure};
use url::Url;
use world_chain_devnet::SUPERCHAIN_GUARDIAN_PRIVATE_KEY;

use crate::it::utils::{
    devnet::try_build_ha_devnet,
    withdrawals::{
        AnchorStateRegistry, IDisputeGame, OptimismPortal, PERMISSIONED_GAME_TYPE,
        build_withdrawal_proof, initiate_withdrawal, wait_for_covering_game,
    },
};

#[ignore = "requires Docker, Foundry, and the full local OP Stack"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn op_permissioned_portal_withdrawal() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let Some(devnet) = try_build_ha_devnet("Portal withdrawal E2E").await? else {
        return Ok(());
    };

    let l1_rpc = devnet.l1_rpc_url().ok_or_eyre("missing L1 RPC")?;
    let portal_address = devnet
        .optimism_portal()
        .ok_or_eyre("missing Portal")?
        .parse()?;

    // Prefunded on both chains, so one key covers the L2 initiation and the L1 prove/finalize.
    let signer: PrivateKeySigner = SUPERCHAIN_GUARDIAN_PRIVATE_KEY.parse()?;
    let withdrawal_sender = signer.address();
    let wallet = EthereumWallet::from(signer);
    let l1_provider = ProviderBuilder::new()
        .wallet(wallet.clone())
        .connect_http(Url::parse(l1_rpc)?);
    let l2_provider = ProviderBuilder::new()
        .wallet(wallet)
        .connect_http(Url::parse(&devnet.l2_rpc_url())?);

    let portal = OptimismPortal::new(portal_address, l1_provider.clone());
    let anchor = AnchorStateRegistry::new(
        portal.anchorStateRegistry().call().await?,
        l1_provider.clone(),
    );
    let factory_address = portal.disputeGameFactory().call().await?;
    ensure!(
        portal.version().call().await? == "5.6.1",
        "devnet Portal version does not match the pinned compatibility target"
    );
    ensure!(
        anchor.disputeGameFactory().call().await? == factory_address,
        "Portal and AnchorStateRegistry disagree on the dispute game factory"
    );
    ensure!(
        anchor.respectedGameType().call().await? == PERMISSIONED_GAME_TYPE,
        "devnet must respect the permissioned game"
    );

    let withdrawal = initiate_withdrawal(l2_provider.clone(), withdrawal_sender).await?;
    let (game_index, game_address, game_l2_block) = wait_for_covering_game(
        l1_provider.clone(),
        factory_address,
        withdrawal.l2_block,
        Duration::from_secs(300),
    )
    .await?;
    let game = IDisputeGame::new(game_address, l1_provider.clone());
    ensure!(
        game.wasRespectedGameTypeWhenCreated().call().await?,
        "covering game was not respected when created"
    );
    ensure!(
        anchor.isGameProper(game_address).call().await?,
        "covering game is not proper"
    );
    let (output_root_proof, withdrawal_proof) =
        build_withdrawal_proof(l2_provider, game_l2_block, withdrawal.hash).await?;
    ensure!(
        portal
            .proveWithdrawalTransaction(
                withdrawal.transaction.clone(),
                U256::from(game_index),
                output_root_proof,
                withdrawal_proof,
            )
            .send()
            .await?
            .get_receipt()
            .await?
            .status(),
        "Portal withdrawal proof transaction reverted"
    );

    // No challenger runs in this preset. Expire the root clock before resolving it.
    let clock = game.maxClockDuration().call().await?;
    let maturity: u64 = portal
        .proofMaturityDelaySeconds()
        .call()
        .await?
        .try_into()?;
    l1_provider
        .anvil_increase_time(clock.max(maturity) + 1)
        .await?;
    l1_provider.evm_mine(None).await?;
    ensure!(
        game.resolveClaim(U256::ZERO, U256::ZERO)
            .send()
            .await?
            .get_receipt()
            .await?
            .status(),
        "root claim resolution reverted"
    );
    ensure!(
        game.resolve().send().await?.get_receipt().await?.status(),
        "game resolution reverted"
    );
    let finality: u64 = portal
        .disputeGameFinalityDelaySeconds()
        .call()
        .await?
        .try_into()?;
    l1_provider.anvil_increase_time(finality + 1).await?;
    l1_provider.evm_mine(None).await?;
    ensure!(
        anchor.isGameClaimValid(game_address).call().await?,
        "resolved game is not a valid Portal claim"
    );

    ensure!(
        portal
            .finalizeWithdrawalTransaction(withdrawal.transaction)
            .send()
            .await?
            .get_receipt()
            .await?
            .status(),
        "Portal withdrawal finalization reverted"
    );
    ensure!(
        portal.finalizedWithdrawals(withdrawal.hash).call().await?,
        "Portal did not persist the finalized withdrawal"
    );
    ensure!(
        game.closeGame().send().await?.get_receipt().await?.status(),
        "closing the permissioned game reverted"
    );
    ensure!(
        anchor.getAnchorRoot().call().await?.l2SequenceNumber >= U256::from(game_l2_block),
        "closing the game did not advance the anchor"
    );
    Ok(())
}
