use std::{borrow::Cow, future::Future, sync::Arc, time::Duration};

use chaincash_offchain::{
    boxes::{Note, ReserveBoxSpec},
    note_history::{NoteHistory, NoteHistoryError, OwnershipEntry},
    oracle::{buyback_nft, oracle_nft},
};
use chaincash_store::scans::ScanType;
use ergo_client::node::{
    endpoints::scan::{RegisteredScan, Scan, ScanBox, TrackingRule},
    NodeError,
};
use ergo_lib::{
    chain::transaction::{ergo_transaction::ErgoTransaction, TxId},
    ergotree_ir::{
        chain::{
            ergo_box::{ErgoBox, RegisterId},
            token::TokenId,
        },
        ergo_tree::ErgoTree,
        serialization::SigmaSerializable,
    },
};
use thiserror::Error;
use tracing::{info, warn};

use crate::{chain::BoxIndex, ServerState};

#[derive(Error, Debug)]
pub enum ScannerError {
    #[error("Node error {0}")]
    NodeError(#[from] NodeError),
    #[error("Box error {0}")]
    BoxError(#[from] chaincash_offchain::boxes::Error),
    #[error("Store error {0}")]
    StoreError(#[from] chaincash_store::Error),
    #[error("Note history error {0}")]
    NoteHistoryError(#[from] chaincash_offchain::note_history::NoteHistoryError),
    #[error("Data input not found for TX {0}")]
    InvalidTransaction(TxId),
    #[error("Transaction {0} not found")]
    TransactionNotFound(TxId),
    #[error("Note {0:?} validation failed at TX id: {1}, reserve contract invalid")]
    InvalidReserveBox(TokenId, TxId),
}

struct ContractScan<'a> {
    scan_type: ScanType,
    scan: Scan<'a>,
}

impl<'a> ContractScan<'a> {
    async fn new(state: &ServerState, scan_type: ScanType) -> Result<Self, ScannerError> {
        let contract = match scan_type {
            ScanType::Reserves => state.compiler.reserve_contract().await?,
            ScanType::Notes => state.compiler.note_contract().await?,
            ScanType::Receipts => state.compiler.receipt_contract().await?,
        };
        let scan = Self::contract_scan(format!("Chaincash {} scan", scan_type.to_str()), contract);
        Ok(Self { scan_type, scan })
    }

    fn contract_scan(
        scan_name: impl Into<std::borrow::Cow<'a, str>>,
        contract: &ErgoTree,
    ) -> Scan<'a> {
        Scan {
            scan_name: scan_name.into(),
            wallet_interaction: "off".into(),
            tracking_rule: TrackingRule::And {
                args: vec![TrackingRule::Contains {
                    register: Some(RegisterId::R1),
                    value: contract.sigma_serialize_bytes().unwrap().into(),
                }],
            },
            remove_offchain: true,
        }
    }
    async fn register(
        &'a self,
        state: &ServerState,
    ) -> Result<chaincash_store::scans::Scan<'a>, ScannerError> {
        let scan_id = state.node.endpoints().scan()?.register(&self.scan).await?;
        let store_scan =
            chaincash_store::scans::Scan::new(scan_id, &*self.scan.scan_name, self.scan_type);
        state.store.scans().add(&store_scan)?;
        Ok(store_scan)
    }
}

// Wait for the next block before re-checking scans
async fn wait_scan_block(state: &ServerState) -> Result<(), ScannerError> {
    let wallet = state.node.endpoints().wallet()?;
    let cur_wallet_height = wallet.status().await?.wallet_height;
    while wallet.status().await?.wallet_height == cur_wallet_height {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Ok(())
}

// Load scans by type. If node changes then wrong scans will be detected and re-registered
// Returns (needs_rescan, scan_type)
async fn load_scan<'a>(
    state: &ServerState,
    scan_type: ScanType,
    node_scans: &[RegisteredScan<'a>],
) -> Result<(bool, Vec<i32>), ScannerError> {
    let contract_scan = ContractScan::new(state, scan_type).await?;
    let scans = state.store.scans().scans_by_type(scan_type)?;
    let registered: Vec<_> = node_scans
        .iter()
        .filter(|node_scan| {
            scans.iter().any(|scan| {
                node_scan.scan_id == scan.scan_id as u32
                    && node_scan.scan.scan_name == scan.scan_name
            })
        })
        .collect();

    if registered
        .iter()
        .any(|registered| registered.scan == contract_scan.scan)
    {
        return Ok((
            false,
            registered
                .into_iter()
                .map(|scan| scan.scan_id as i32)
                .collect(),
        ));
    } else {
        warn!("Scan invalidated, re-registering");
    }

    let scan_id = contract_scan.register(state).await?.scan_id;
    Ok((
        true,
        registered
            .into_iter()
            .map(|scan| scan.scan_id as i32)
            .chain(std::iter::once(scan_id))
            .collect(),
    ))
}

async fn get_all_scan_boxes(
    scan_ids: &[i32],
    state: &ServerState,
) -> Result<Vec<ScanBox>, ScannerError> {
    let mut scan_boxes = vec![];
    for scan in scan_ids {
        scan_boxes.extend_from_slice(
            &state
                .node
                .extensions()
                .get_all_unspent_boxes(*scan as u32, false)
                .await?,
        );
    }
    Ok(scan_boxes)
}

async fn reserve_scanner(state: Arc<ServerState>, scan_ids: Vec<i32>) -> Result<(), ScannerError> {
    loop {
        let scan_boxes = get_all_scan_boxes(&scan_ids, &state).await?;
        for scan_box in &scan_boxes {
            match ReserveBoxSpec::try_from(&scan_box.ergo_box) {
                Ok(reserve_box) => {
                    state.store.reserves().add_or_update(&reserve_box)?;
                }
                Err(e) => warn!(
                    "Failed to import box {} from scan, err: {e}",
                    scan_box.ergo_box.box_id()
                ),
            }
        }
        state
            .store
            .reserves()
            .delete_not_in(scan_boxes.iter().map(|b| b.ergo_box.box_id()))?
            .into_iter()
            .for_each(|deleted| info!("Deleting box id: {deleted}"));
        wait_scan_block(&state).await?;
    }
}

async fn note_backward_scan(
    state: &ServerState,
    box_index: &BoxIndex,
    note_box: ErgoBox,
    inclusion_height: Option<u32>,
) -> Result<Note, ScannerError> {
    let chain = &state.chain;
    let note_token_id = note_box.tokens.as_ref().unwrap().first().token_id;
    let mut history = Vec::new();
    let mut cur_box = Cow::Borrowed(&note_box);
    let mut cur_height = inclusion_height;
    'outer: loop {
        if let Some((id, old_note)) = state.store.notes().get_by_box_id(&cur_box.box_id())? {
            history.extend(old_note.history.ownership_entries().iter().rev().cloned());
            state.store.notes().delete_note(id)?;
            break;
        }
        let tx = chain
            .transaction(&cur_box.transaction_id, cur_height)
            .await?
            .ok_or(ScannerError::TransactionNotFound(cur_box.transaction_id))?;
        if TokenId::from(tx.inputs.first().box_id) == note_token_id {
            // Found transaction where token was minted. Verify all tokens were sent to note contract
            let output_count = tx
                .outputs()
                .iter()
                .flat_map(|output| output.tokens.as_ref().into_iter().flatten())
                .filter(|t| t.token_id == note_token_id)
                .count();
            if output_count == 1 {
                break;
            }
        }
        let Some(reserve_input) = tx.data_inputs().map(|di| &di[0]) else {
            return Err(ScannerError::InvalidTransaction(tx.id()));
        };
        let Some((reserve_box, _)) = chain.box_by_id(&reserve_input.box_id, box_index).await?
        else {
            return Err(ScannerError::InvalidReserveBox(note_token_id, tx.id()));
        };
        let reserve_box = ReserveBoxSpec::try_from(&reserve_box)?;
        if reserve_box.ergo_box().ergo_tree != *state.compiler.reserve_contract().await? {
            return Err(ScannerError::InvalidReserveBox(note_token_id, tx.id()));
        }
        for input in tx.inputs.iter() {
            // Without an indexer only boxes tracked by the note scan can be found. Any other input
            // can't be a note box, so skipping it is fine
            let Some((input_box, input_height)) = chain.box_by_id(&input.box_id, box_index).await?
            else {
                continue;
            };
            if let Some(token) = input_box.tokens.as_ref().map(|tokens| tokens.first()) {
                if token.token_id == note_token_id
                    && input_box.ergo_tree == *state.compiler.note_contract().await?
                {
                    let ownership_entry = OwnershipEntry::from_context_extension(
                        *token.amount.as_u64(),
                        reserve_box.identifier,
                        &input.spending_proof.extension,
                    )?;
                    history.push(ownership_entry);
                    cur_box = Cow::Owned(input_box);
                    cur_height = input_height;
                    continue 'outer;
                }
            }
        }
        return Err(ScannerError::InvalidTransaction(tx.id()));
    }
    let note_history = history.into_iter().rev().try_fold(
        NoteHistory::new(),
        |mut history, entry| -> Result<NoteHistory, NoteHistoryError> {
            history.add_commitment(entry)?;
            Ok(history)
        },
    )?;
    let note = Note::new(note_box, note_history)?;
    info!(
        "Added note box id {}, identifier: {:?}",
        note.ergo_box().box_id(),
        note.note_id
    );
    Ok(note)
}

async fn note_scanner(
    state: Arc<ServerState>,
    scan_ids: Vec<i32>,
    reserve_scan_ids: Vec<i32>,
) -> Result<(), ScannerError> {
    let lookup_scan_ids: Vec<i32> = scan_ids.iter().chain(&reserve_scan_ids).copied().collect();
    loop {
        let scan_boxes = get_all_scan_boxes(&scan_ids, &state).await?;
        let mut box_index: Option<BoxIndex> = None;
        for scan_box in &scan_boxes {
            let box_id = scan_box.ergo_box.box_id();
            if state.store.ergo_boxes().get_by_id(box_id)?.is_some() {
                info!("Skipping box {}", scan_box.ergo_box.box_id());
                continue;
            }
            // Only built when needed: fetches all spent and unspent note/reserve boxes if the node
            // has no extra index
            let box_index = match box_index {
                Some(ref index) => index,
                None => match state.chain.box_index(&lookup_scan_ids).await {
                    Ok(index) => box_index.insert(index),
                    Err(e) => {
                        warn!("Failed to load scan boxes, retrying next block: {e}");
                        break;
                    }
                },
            };
            match note_backward_scan(
                &state,
                box_index,
                scan_box.ergo_box.clone(),
                scan_box.inclusion_height,
            )
            .await
            {
                Ok(note) => {
                    state.store.notes().add_note(&note)?;
                }
                Err(e) => warn!(
                    "Filtered invalid note box id {} from scan, error {e:?}",
                    box_id
                ),
            }
        }
        state
            .store
            .notes()
            .delete_not_in(scan_boxes.iter().map(|b| b.ergo_box.box_id()))?
            .into_iter()
            .for_each(|deleted| info!("Deleting box id: {deleted}"));
        wait_scan_block(&state).await?;
    }
}

/// Delay before a scanner is started again after an error
const RESTART_DELAY: Duration = Duration::from_secs(5);

// A scanner only returns when it fails, for example when the node is restarted. Start it again then
async fn keep_running<F, Fut>(name: &str, delay: Duration, mut scanner: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(), ScannerError>>,
{
    loop {
        if let Err(e) = scanner().await {
            warn!("{name} scanner failed, restarting it: {e}");
        }
        tokio::time::sleep(delay).await;
    }
}

pub async fn start_scanner(state: Arc<ServerState>) -> Result<(), ScannerError> {
    let scans = state.node.endpoints().scan()?.list_all().await?;
    let (mut needs_rescan, reserve_scans) = load_scan(&state, ScanType::Reserves, &scans).await?;
    let (rescan, note_scans) = load_scan(&state, ScanType::Notes, &scans).await?;
    needs_rescan |= rescan;
    if state.chain.has_indexer().await? {
        info!("Node extra indexing enabled, using indexer API");
    } else {
        info!("Node extra indexing not enabled, using scans for blockchain lookups");
        // Oracle & buyback boxes are needed for note redemption. Without an indexer they are
        // found through scans
        let is_mainnet = state.node.endpoints().root()?.info().await?.network == "mainnet";
        needs_rescan |= state
            .chain
            .ensure_token_scan("Chaincash oracle scan", oracle_nft(is_mainnet))
            .await?;
        needs_rescan |= state
            .chain
            .ensure_token_scan("Chaincash buyback scan", buyback_nft(is_mainnet))
            .await?;
    }
    if needs_rescan {
        //Rescan from block #1,318_639. This height can be increased later when chaincash is deployed
        let _ = state.node.endpoints().wallet()?.rescan(1_318_639).await;
    }
    let (reserve_state, reserve_scan_ids) = (state.clone(), reserve_scans.clone());
    tokio::spawn(keep_running("Reserve", RESTART_DELAY, move || {
        reserve_scanner(reserve_state.clone(), reserve_scan_ids.clone())
    }));
    tokio::spawn(keep_running("Note", RESTART_DELAY, move || {
        note_scanner(state.clone(), note_scans.clone(), reserve_scans.clone())
    }));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chaincash_store::ChainCashStore;
    use ergo_client::node::NodeClient;

    // Nothing listens on this port
    const UNREACHABLE_NODE: &str = "http://127.0.0.1:1";

    #[tokio::test]
    async fn scanners_return_node_errors() {
        let timeout = Duration::from_secs(5);
        let node = NodeClient::from_url_str(UNREACHABLE_NODE, "hello".into(), timeout).unwrap();
        let store = ChainCashStore::open_in_memory().unwrap();
        let state = Arc::new(ServerState::new(node, "hello", store, vec![]).unwrap());

        let reserves = reserve_scanner(state.clone(), vec![1]).await;
        assert!(matches!(reserves, Err(ScannerError::NodeError(_))));
        let notes = note_scanner(state, vec![2], vec![1]).await;
        assert!(matches!(notes, Err(ScannerError::NodeError(_))));
    }

    #[tokio::test]
    async fn failed_scanner_is_restarted() {
        let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
        let scanner = tokio::spawn(keep_running("Test", Duration::ZERO, move || {
            started.send(()).unwrap();
            async { Err(ScannerError::TransactionNotFound(TxId::zero())) }
        }));
        for _ in 0..3 {
            starts.recv().await.unwrap();
        }
        scanner.abort();
    }
}
