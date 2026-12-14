use alloy_primitives::{Address, B256};
use alloy_sol_types::sol;
use serde::{Deserialize, Serialize};

sol! {
    #[derive(Debug, Serialize, Deserialize)]
    struct WithdrawalTransaction {
        uint256 nonce;
        address sender;
        address target;
        uint256 value;
        uint256 gasLimit;
        bytes data;
    }

    struct OutputRootProof {
        bytes32 version;
        bytes32 stateRoot;
        bytes32 messagePasserStorageRoot;
        bytes32 latestBlockhash;
    }

    #[sol(rpc)]
    interface L2ToL1MessagePasser {
        event MessagePassed(
            uint256 indexed nonce,
            address indexed sender,
            address indexed target,
            uint256 value,
            uint256 gasLimit,
            bytes data,
            bytes32 withdrawalHash
        );

        function initiateWithdrawal(address target, uint256 gasLimit, bytes data) external payable;
    }

    #[sol(rpc)]
    interface OptimismPortal {
        function anchorStateRegistry() external view returns (address);
        function disputeGameFactory() external view returns (address);
        function disputeGameFinalityDelaySeconds() external view returns (uint256);
        function proofMaturityDelaySeconds() external view returns (uint256);
        function version() external view returns (string);
        function proveWithdrawalTransaction(
            WithdrawalTransaction tx_,
            uint256 disputeGameIndex,
            OutputRootProof outputRootProof,
            bytes[] withdrawalProof
        ) external;
        function finalizeWithdrawalTransaction(WithdrawalTransaction tx_) external;
        function finalizedWithdrawals(bytes32 withdrawalHash) external view returns (bool);
    }

    #[sol(rpc)]
    interface AnchorStateRegistry {
        function isGameClaimValid(IDisputeGame _game) public view returns (bool);
        function paused() external view returns (bool);
        function isGameProper(IDisputeGame _game) external view returns (bool);
        function isGameRegistered(IDisputeGame _game) external view returns (bool);
        function isGameBlacklisted(IDisputeGame _game) external view returns (bool);
        function isGameRetired(IDisputeGame _game) external view returns (bool);
        function isGameRespected(IDisputeGame _game) external view returns (bool);
        function isGameFinalized(IDisputeGame _game) external view returns (bool);
    }

    #[sol(rpc)]
    interface IDisputeGameFactory {
        event DisputeGameCreated(address indexed disputeProxy, uint32 indexed gameType, bytes32 indexed rootClaim);

        function create(uint32 gameType, bytes32 rootClaim, bytes calldata extraData)
            external
            payable
            returns (address proxy);
        function games(uint32 gameType, bytes32 rootClaim, bytes calldata extraData)
            external
            view
            returns (address proxy, uint64 timestamp);
        function gameAtIndex(uint256 index)
            external
            view
            returns (uint32 gameType, uint64 timestamp, address proxy);
        function gameCount() external view returns (uint256 gameCount);
        function gameImpls(uint32 gameType) external view returns (address impl);
        function initBonds(uint32 gameType) external view returns (uint256 bond);
        function getGameUUID(uint32 gameType, bytes32 rootClaim, bytes calldata extraData)
            external
            pure
            returns (bytes32 uuid);
    }

    #[sol(rpc)]
    interface IDisputeGame {
        function status() external view returns (uint8);
        function l2SequenceNumber() external view returns (uint256);
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct InitiatedWithdrawal {
    pub transaction: WithdrawalTransaction,
    pub hash: B256,
    pub l2_block: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ProveWithdrawal {
    pub transaction: WithdrawalTransaction,
    pub hash: B256,
    pub game_index: u64,
    pub game_l2_block: u64,
    pub game_addr: Address,
    pub proven_at: u64,
}
