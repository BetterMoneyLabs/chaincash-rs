use std::{borrow::Cow, sync::Arc, time::Duration};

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
    ergotree_interpreter::sigma_protocol::prover::ContextExtension,
    ergotree_ir::{
        chain::{
            ergo_box::{ErgoBox, RegisterId},
            token::TokenId,
        },
        ergo_tree::ErgoTree,
        mir::constant::TryExtractInto,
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
    #[error("Reserve box for note {0:?} not found at TX id: {1}")]
    ReserveBoxNotFound(TokenId, TxId),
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

const SCAN_RETRY_DELAY: Duration = Duration::from_secs(5);

async fn sync_reserves_once(state: &ServerState, scan_ids: &[i32]) -> Result<(), ScannerError> {
    let scan_boxes = get_all_scan_boxes(scan_ids, state).await?;
    let mut completed_pass = true;
    for scan_box in &scan_boxes {
        match ReserveBoxSpec::try_from(&scan_box.ergo_box) {
            Ok(reserve_box) => {
                if let Err(e) = state.store.reserves().add_or_update(&reserve_box) {
                    completed_pass = false;
                    warn!(
                        "Failed to store reserve box {}, err: {e}",
                        scan_box.ergo_box.box_id()
                    );
                }
            }
            Err(e) => warn!(
                "Failed to import box {} from scan, err: {e}",
                scan_box.ergo_box.box_id()
            ),
        }
    }
    if completed_pass {
        state
            .store
            .reserves()
            .delete_not_in(scan_boxes.iter().map(|b| b.ergo_box.box_id()))?
            .into_iter()
            .for_each(|deleted| info!("Deleting box id: {deleted}"));
    }
    Ok(())
}

async fn reserve_scanner(state: Arc<ServerState>, scan_ids: Vec<i32>) {
    loop {
        if let Err(e) = sync_reserves_once(&state, &scan_ids).await {
            warn!("Reserve scan iteration failed, retrying: {e}");
            tokio::time::sleep(SCAN_RETRY_DELAY).await;
            continue;
        }
        if let Err(e) = wait_scan_block(&state).await {
            warn!("Waiting for next block in reserve scanner failed, retrying: {e}");
            tokio::time::sleep(SCAN_RETRY_DELAY).await;
        }
    }
}

fn input_targets_output(extension: &ContextExtension, output_index: u16) -> bool {
    let extract_output_index = |var_id: u8| {
        extension
            .values
            .get(&var_id)
            .and_then(|val| val.clone().try_extract_into::<i8>().ok())
            .and_then(|idx| u16::try_from(idx).ok())
    };
    let Some(action_index) = extract_output_index(0) else {
        return false;
    };
    action_index == output_index || extract_output_index(4) == Some(output_index)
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
        if let Some((_, old_note)) = state.store.notes().get_by_box_id(&cur_box.box_id())? {
            history.extend(old_note.history.ownership_entries().iter().rev().cloned());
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
            return Err(ScannerError::ReserveBoxNotFound(note_token_id, tx.id()));
        };
        let reserve_box = ReserveBoxSpec::try_from(&reserve_box)?;
        if reserve_box.ergo_box().ergo_tree != *state.compiler.reserve_contract().await? {
            return Err(ScannerError::InvalidReserveBox(note_token_id, tx.id()));
        }
        for input in tx.inputs.iter() {
            if !input_targets_output(&input.spending_proof.extension, cur_box.index) {
                continue;
            }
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

async fn sync_notes_once(
    state: &ServerState,
    scan_ids: &[i32],
    lookup_scan_ids: &[i32],
) -> Result<(), ScannerError> {
    let scan_boxes = get_all_scan_boxes(scan_ids, state).await?;
    let mut box_index: Option<BoxIndex> = None;
    let mut completed_pass = true;
    for scan_box in &scan_boxes {
        let box_id = scan_box.ergo_box.box_id();
        match state.store.ergo_boxes().get_by_id(box_id) {
            Ok(Some(_)) => {
                info!("Skipping box {}", box_id);
                continue;
            }
            Ok(None) => {}
            Err(e) => {
                warn!("Failed to look up note box {box_id} in store: {e}");
                completed_pass = false;
                continue;
            }
        }
        // Only built when needed: fetches all spent and unspent note/reserve boxes if the node
        // has no extra index
        let box_index = match box_index {
            Some(ref index) => index,
            None => match state.chain.box_index(lookup_scan_ids).await {
                Ok(index) => box_index.insert(index),
                Err(e) => {
                    warn!("Failed to load scan boxes, retrying next block: {e}");
                    completed_pass = false;
                    break;
                }
            },
        };
        match note_backward_scan(
            state,
            box_index,
            scan_box.ergo_box.clone(),
            scan_box.inclusion_height,
        )
        .await
        {
            Ok(note) => {
                if let Err(e) = state.store.notes().add_note(&note) {
                    warn!("Failed to persist note box {box_id}: {e}");
                    completed_pass = false;
                }
            }
            Err(e) => {
                if matches!(
                    e,
                    ScannerError::NodeError(_)
                        | ScannerError::StoreError(_)
                        | ScannerError::TransactionNotFound(_)
                        | ScannerError::ReserveBoxNotFound(_, _)
                ) {
                    completed_pass = false;
                }
                warn!(
                    "Filtered invalid note box id {} from scan, error {e:?}",
                    box_id
                );
            }
        }
    }
    if completed_pass {
        state
            .store
            .notes()
            .delete_not_in(scan_boxes.iter().map(|b| b.ergo_box.box_id()))?
            .into_iter()
            .for_each(|deleted| info!("Deleting box id: {deleted}"));
    }
    Ok(())
}

async fn note_scanner(state: Arc<ServerState>, scan_ids: Vec<i32>, reserve_scan_ids: Vec<i32>) {
    let lookup_scan_ids: Vec<i32> = scan_ids.iter().chain(&reserve_scan_ids).copied().collect();
    loop {
        if let Err(e) = sync_notes_once(&state, &scan_ids, &lookup_scan_ids).await {
            warn!("Note scan iteration failed, retrying: {e}");
            tokio::time::sleep(SCAN_RETRY_DELAY).await;
            continue;
        }
        if let Err(e) = wait_scan_block(&state).await {
            warn!("Waiting for next block in note scanner failed, retrying: {e}");
            tokio::time::sleep(SCAN_RETRY_DELAY).await;
        }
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
    tokio::spawn(reserve_scanner(state.clone(), reserve_scans.clone()));
    tokio::spawn(note_scanner(state.clone(), note_scans, reserve_scans));
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use std::time::Duration;

    use chaincash_offchain::{
        boxes::{Note, ReserveBoxSpec},
        note_history::{NoteHistory, OwnershipEntry, Signature},
    };
    use chaincash_store::{ChainCashStore, Update};
    use ergo_client::node::NodeClient;
    use ergo_lib::{
        chain::{
            ergo_box::box_builder::ErgoBoxCandidateBuilder,
            transaction::{DataInput, Input, Transaction, TxId},
        },
        ergo_chain_types::{ec_point::generator, BlockId, Digest32, EcPoint},
        ergotree_interpreter::sigma_protocol::{
            private_input::DlogProverInput,
            prover::{ContextExtension, ProofBytes, ProverResult},
        },
        ergotree_ir::{
            chain::{
                address::{Address, NetworkAddress, NetworkPrefix},
                ergo_box::{
                    box_value::BoxValue, ErgoBox, ErgoBoxCandidate, NonMandatoryRegisterId,
                },
                token::{Token, TokenAmount, TokenId},
            },
            ergo_tree::ErgoTree,
            serialization::SigmaSerializable,
            sigma_protocol::sigma_boolean::ProveDlog,
        },
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::{input_targets_output, note_backward_scan, sync_notes_once, sync_reserves_once};
    use crate::{chain::BoxIndex, scanner::ScannerError, ServerState};

    fn dummy_signature(scalar_byte: u8) -> Signature {
        let mut bytes = generator().sigma_serialize_bytes().unwrap();
        let mut z = [0u8; 32];
        z[31] = scalar_byte;
        bytes.extend_from_slice(&z);
        Signature::try_from(&bytes[..]).unwrap()
    }

    fn p2pk_script_and_address(secret: &DlogProverInput) -> (ErgoTree, String) {
        let address = Address::P2Pk(secret.public_image());
        let tree = address.script().unwrap();
        let encoded = NetworkAddress::new(NetworkPrefix::Mainnet, &address).to_base58();
        (tree, encoded)
    }

    fn make_reserve(
        reserve_tree: ErgoTree,
        owner: EcPoint,
        token_byte: u8,
        value: u64,
        tx_byte: u8,
    ) -> ReserveBoxSpec {
        let mut builder =
            ErgoBoxCandidateBuilder::new(BoxValue::new(value).unwrap(), reserve_tree, 100);
        builder.set_register_value(NonMandatoryRegisterId::R4, owner.into());
        builder.add_token(Token {
            token_id: TokenId::from(Digest32::from([token_byte; 32])),
            amount: TokenAmount::try_from(1).unwrap(),
        });
        let candidate = builder.build().unwrap();
        let ergo_box =
            ErgoBox::from_box_candidate(&candidate, TxId(Digest32::from([tx_byte; 32])), 0)
                .unwrap();
        ReserveBoxSpec::try_from(&ergo_box).unwrap()
    }

    fn make_note_candidate(
        note_tree: ErgoTree,
        owner: EcPoint,
        note_token_id: TokenId,
        amount: u64,
        history: &NoteHistory,
        chain_len: i64,
    ) -> ErgoBoxCandidate {
        let mut builder = ErgoBoxCandidateBuilder::new(BoxValue::SAFE_USER_MIN, note_tree, 100);
        builder.add_token(Token {
            token_id: note_token_id,
            amount: TokenAmount::try_from(amount).unwrap(),
        });
        builder.set_register_value(NonMandatoryRegisterId::R4, history.to_avltree().into());
        builder.set_register_value(NonMandatoryRegisterId::R5, owner.into());
        builder.set_register_value(NonMandatoryRegisterId::R6, chain_len.into());
        builder.build().unwrap()
    }

    async fn spawn_mock_node<F>(handler: F) -> String
    where
        F: Fn(&str, &str) -> (u16, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 65536];
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("GET");
                    let path = parts.next().unwrap_or("/");
                    let (status, body) = handler(method, path);
                    let status_text = match status {
                        200 => "OK",
                        404 => "Not Found",
                        _ => "Internal Server Error",
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} {status_text}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn input_targets_output_matches_recipient_and_change_indices() {
        let mut ext = ContextExtension::empty();
        assert!(!input_targets_output(&ext, 0));

        ext.values.insert(0, 0i8.into());
        ext.values.insert(4, 2i8.into());
        assert!(input_targets_output(&ext, 0));
        assert!(!input_targets_output(&ext, 1));
        assert!(input_targets_output(&ext, 2));

        let mut redeem_ext = ContextExtension::empty();
        redeem_ext.values.insert(0, (-1i8).into());
        redeem_ext.values.insert(4, 0i8.into());
        assert!(!input_targets_output(&redeem_ext, 0));

        let mut missing_action_ext = ContextExtension::empty();
        missing_action_ext.values.insert(4, 0i8.into());
        assert!(!input_targets_output(&missing_action_ext, 0));
    }

    #[tokio::test]
    async fn sync_once_propagates_transient_node_error_without_pruning_store() {
        let base_url = spawn_mock_node(|_, _| {
            (
                500,
                r#"{"error":500,"reason":"internal","detail":"node temporarily unavailable"}"#
                    .to_owned(),
            )
        })
        .await;

        let store = ChainCashStore::open_in_memory().unwrap();
        store.update().unwrap();

        let owner = generator();
        let script = Address::P2Pk(ProveDlog::new(owner.clone()))
            .script()
            .unwrap();
        let reserve = make_reserve(script.clone(), owner.clone(), 0x11, 2_000_000_000, 0x01);
        store.reserves().add_or_update(&reserve).unwrap();

        let note_token_id = TokenId::from(Digest32::from([0x22; 32]));
        let history = NoteHistory::new();
        let note_box = ErgoBox::from_box_candidate(
            &make_note_candidate(script, owner, note_token_id, 500, &history, 0),
            TxId(Digest32::from([0x02; 32])),
            0,
        )
        .unwrap();
        let note = Note::new(note_box.clone(), history).unwrap();
        store.notes().add_note(&note).unwrap();

        let node = NodeClient::from_url_str(&base_url, "hello".to_owned(), Duration::from_secs(5))
            .unwrap();
        let state = ServerState::new(node, "hello", store, vec![]).unwrap();

        assert!(matches!(
            sync_reserves_once(&state, &[1]).await,
            Err(ScannerError::NodeError(_))
        ));
        assert!(state
            .store
            .reserves()
            .get_reserve_by_identifier(&reserve.identifier)
            .is_ok());

        assert!(matches!(
            sync_notes_once(&state, &[2], &[2, 1]).await,
            Err(ScannerError::NodeError(_))
        ));
        assert!(state
            .store
            .notes()
            .get_by_box_id(&note_box.box_id())
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn note_backward_scan_and_sync_preserve_cached_parent_for_splits_and_errors() {
        let reserve_sk = DlogProverInput::random();
        let receipt_sk = DlogProverInput::random();
        let note_sk = DlogProverInput::random();
        let (reserve_tree, reserve_addr) = p2pk_script_and_address(&reserve_sk);
        let (_receipt_tree, receipt_addr) = p2pk_script_and_address(&receipt_sk);
        let (note_tree, note_addr) = p2pk_script_and_address(&note_sk);

        let owner = generator();
        let reserve = make_reserve(reserve_tree, owner.clone(), 0x41, 2_000_000_000, 0x41);
        let note_token_id = TokenId::from(Digest32::from([0x42; 32]));

        // Build cached parent note with 1 existing commitment.
        let mut parent_history = NoteHistory::new();
        parent_history
            .add_commitment(OwnershipEntry {
                reserve_id: reserve.identifier,
                amount: 1000,
                signature: dummy_signature(1),
            })
            .unwrap();
        let parent_box = ErgoBox::from_box_candidate(
            &make_note_candidate(
                note_tree.clone(),
                owner.clone(),
                note_token_id,
                1000,
                &parent_history,
                1,
            ),
            TxId(Digest32::from([0x51; 32])),
            0,
        )
        .unwrap();
        let parent_note = Note::new(parent_box.clone(), parent_history.clone()).unwrap();

        // Build a split transaction spending parent_box into two sibling note outputs (index 0 and 1).
        let sig2 = dummy_signature(2);
        let mut child_history = parent_history.clone();
        child_history
            .add_commitment(OwnershipEntry {
                reserve_id: reserve.identifier,
                amount: 1000,
                signature: sig2.clone(),
            })
            .unwrap();
        let child_candidate_0 = make_note_candidate(
            note_tree.clone(),
            owner.clone(),
            note_token_id,
            600,
            &child_history,
            2,
        );
        let child_candidate_1 = make_note_candidate(
            note_tree.clone(),
            owner.clone(),
            note_token_id,
            400,
            &child_history,
            2,
        );

        let mut ext = ContextExtension::empty();
        ext.values.insert(0, 0i8.into());
        ext.values.insert(1, sig2.a().clone().into());
        ext.values.insert(2, sig2.z_bytes().into());
        ext.values.insert(4, 1i8.into());

        let split_input = Input {
            box_id: parent_box.box_id(),
            spending_proof: ProverResult {
                proof: ProofBytes::Empty,
                extension: ext,
            }
            .into(),
        };
        let split_tx = Transaction::new(
            vec![split_input].try_into().unwrap(),
            Some(
                vec![DataInput {
                    box_id: reserve.box_id(),
                }]
                .try_into()
                .unwrap(),
            ),
            vec![child_candidate_0, child_candidate_1]
                .try_into()
                .unwrap(),
        )
        .unwrap();
        let child_box_0 = split_tx.outputs.get(0).unwrap().clone();
        let child_box_1 = split_tx.outputs.get(1).unwrap().clone();

        // Also build an invalid child referencing the same split tx with mismatched R6 length.
        let invalid_child_box = ErgoBox::from_box_candidate(
            &make_note_candidate(note_tree, owner, note_token_id, 600, &child_history, 99),
            split_tx.id(),
            0,
        )
        .unwrap();

        let block_id = BlockId(Digest32::from([0x77; 32]));
        let split_tx_id_str = split_tx.id().to_string();
        let block_id_str = block_id.to_string();
        let reserve_box_id_str = reserve.box_id().to_string();
        let parent_box_id_str = parent_box.box_id().to_string();

        let mut boxes_by_id = HashMap::new();
        for (idx, b) in [(1u64, reserve.ergo_box()), (2u64, &parent_box)] {
            let mut val = serde_json::to_value(b).unwrap();
            val.as_object_mut()
                .unwrap()
                .insert("globalIndex".to_owned(), serde_json::json!(idx));
            val.as_object_mut()
                .unwrap()
                .insert("spentTransactionId".to_owned(), serde_json::Value::Null);
            boxes_by_id.insert(b.box_id().to_string(), val.to_string());
        }

        let scan_boxes_json = serde_json::json!([
            {
                "confirmationsNum": 1,
                "spendingTransaction": null,
                "spendingHeight": null,
                "inclusionHeight": 100,
                "box": child_box_0
            },
            {
                "confirmationsNum": 1,
                "spendingTransaction": null,
                "spendingHeight": null,
                "inclusionHeight": 100,
                "box": child_box_1
            }
        ])
        .to_string();
        let block_txs_json = serde_json::json!({ "transactions": [split_tx] }).to_string();
        let indexed_tx_json = serde_json::json!({
            "id": split_tx_id_str,
            "blockId": block_id_str,
            "inputs": [],
            "outputs": [],
            "dataInputs": []
        })
        .to_string();

        let compile_calls = Arc::new(AtomicUsize::new(0));
        let base_url = spawn_mock_node(move |method, path| {
            if method == "GET" && path == "/info" {
                return (
                    200,
                    r#"{"network":"mainnet","difficulty":1,"fullHeight":100,"headersHeight":100}"#
                        .to_owned(),
                );
            }
            if method == "GET" && path == "/blockchain/indexedHeight" {
                return (200, r#"{"indexedHeight":100,"fullHeight":100}"#.to_owned());
            }
            if method == "POST" && path == "/script/p2sAddress" {
                let n = compile_calls.fetch_add(1, Ordering::SeqCst);
                let addr = match n {
                    0 => &reserve_addr,
                    1 => &receipt_addr,
                    _ => &note_addr,
                };
                return (200, serde_json::json!({ "address": addr }).to_string());
            }
            if method == "GET" && path == format!("/blockchain/transaction/byId/{split_tx_id_str}")
            {
                return (200, indexed_tx_json.clone());
            }
            if method == "GET" && path == format!("/blocks/{block_id_str}/transactions") {
                return (200, block_txs_json.clone());
            }
            if method == "GET" && path == format!("/blockchain/box/byId/{reserve_box_id_str}") {
                return (200, boxes_by_id[&reserve_box_id_str].clone());
            }
            if method == "GET" && path == format!("/blockchain/box/byId/{parent_box_id_str}") {
                return (200, boxes_by_id[&parent_box_id_str].clone());
            }
            if method == "GET" && path.starts_with("/scan/unspentBoxes/2") {
                if path.contains("offset=0") {
                    return (200, scan_boxes_json.clone());
                }
                return (200, "[]".to_owned());
            }
            (
                404,
                r#"{"error":404,"reason":"not.found","detail":"not found"}"#.to_owned(),
            )
        })
        .await;

        let store = ChainCashStore::open_in_memory().unwrap();
        store.update().unwrap();
        store.notes().add_note(&parent_note).unwrap();

        let node = NodeClient::from_url_str(&base_url, "hello".to_owned(), Duration::from_secs(5))
            .unwrap();
        let state = ServerState::new(node, "hello", store, vec![]).unwrap();

        // Failing child validation must not remove the cached parent record.
        let err = note_backward_scan(&state, &BoxIndex::default(), invalid_child_box, Some(100))
            .await
            .err()
            .expect("invalid child must fail validation");
        assert!(matches!(err, ScannerError::BoxError(_)));
        assert!(state
            .store
            .notes()
            .get_by_box_id(&parent_box.box_id())
            .unwrap()
            .is_some());

        // Both split siblings must reuse the cached parent (mint tx is intentionally absent in mock).
        sync_notes_once(&state, &[2], &[2, 1]).await.unwrap();

        let (_, stored_0) = state
            .store
            .notes()
            .get_by_box_id(&child_box_0.box_id())
            .unwrap()
            .expect("first split output stored");
        let (_, stored_1) = state
            .store
            .notes()
            .get_by_box_id(&child_box_1.box_id())
            .unwrap()
            .expect("second split output stored");
        assert_eq!(stored_0.history.digest(), child_history.digest());
        assert_eq!(stored_1.history.digest(), child_history.digest());
        // Spent parent is pruned once the full pass succeeds.
        assert!(state
            .store
            .notes()
            .get_by_box_id(&parent_box.box_id())
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn sync_notes_once_skips_pruning_when_box_index_fails_transiently() {
        let owner = generator();
        let script = Address::P2Pk(ProveDlog::new(owner.clone()))
            .script()
            .unwrap();
        let note_token_id = TokenId::from(Digest32::from([0x66; 32]));
        let history = NoteHistory::new();
        let parent_box = ErgoBox::from_box_candidate(
            &make_note_candidate(
                script.clone(),
                owner.clone(),
                note_token_id,
                500,
                &history,
                0,
            ),
            TxId(Digest32::from([0x61; 32])),
            0,
        )
        .unwrap();
        let parent_note = Note::new(parent_box.clone(), history.clone()).unwrap();
        let child_box = ErgoBox::from_box_candidate(
            &make_note_candidate(script, owner, note_token_id, 500, &history, 0),
            TxId(Digest32::from([0x62; 32])),
            0,
        )
        .unwrap();

        let scan_boxes_json = serde_json::json!([
            {
                "confirmationsNum": 1,
                "spendingTransaction": null,
                "spendingHeight": null,
                "inclusionHeight": 100,
                "box": child_box
            }
        ])
        .to_string();

        let base_url = spawn_mock_node(move |method, path| {
            if method == "GET" && path.starts_with("/scan/unspentBoxes/2") {
                if path.contains("offset=0") {
                    return (200, scan_boxes_json.clone());
                }
                return (200, "[]".to_owned());
            }
            if method == "GET" && path == "/blockchain/indexedHeight" {
                return (
                    500,
                    r#"{"error":500,"reason":"internal","detail":"transient lookup error"}"#
                        .to_owned(),
                );
            }
            (
                500,
                r#"{"error":500,"reason":"internal","detail":"transient scan error"}"#.to_owned(),
            )
        })
        .await;

        let store = ChainCashStore::open_in_memory().unwrap();
        store.update().unwrap();
        store.notes().add_note(&parent_note).unwrap();

        let node = NodeClient::from_url_str(&base_url, "hello".to_owned(), Duration::from_secs(5))
            .unwrap();
        let state = ServerState::new(node, "hello", store, vec![]).unwrap();

        sync_notes_once(&state, &[2], &[2, 1]).await.unwrap();
        // Cached parent must remain stored when the pass encounters a transient node error.
        assert!(state
            .store
            .notes()
            .get_by_box_id(&parent_box.box_id())
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn sync_notes_once_skips_pruning_when_transaction_lookup_returns_not_found() {
        let owner = generator();
        let script = Address::P2Pk(ProveDlog::new(owner.clone()))
            .script()
            .unwrap();
        let note_token_id = TokenId::from(Digest32::from([0x77; 32]));
        let history = NoteHistory::new();
        let parent_box = ErgoBox::from_box_candidate(
            &make_note_candidate(
                script.clone(),
                owner.clone(),
                note_token_id,
                500,
                &history,
                0,
            ),
            TxId(Digest32::from([0x71; 32])),
            0,
        )
        .unwrap();
        let parent_note = Note::new(parent_box.clone(), history.clone()).unwrap();
        let child_box = ErgoBox::from_box_candidate(
            &make_note_candidate(script, owner, note_token_id, 500, &history, 0),
            TxId(Digest32::from([0x72; 32])),
            0,
        )
        .unwrap();

        let scan_boxes_json = serde_json::json!([
            {
                "confirmationsNum": 1,
                "spendingTransaction": null,
                "spendingHeight": null,
                "inclusionHeight": 100,
                "box": child_box
            }
        ])
        .to_string();

        let base_url = spawn_mock_node(move |method, path| {
            if method == "GET" && path == "/blockchain/indexedHeight" {
                return (200, r#"{"indexedHeight":100,"fullHeight":100}"#.to_owned());
            }
            if method == "GET" && path.starts_with("/scan/unspentBoxes/2") {
                if path.contains("offset=0") {
                    return (200, scan_boxes_json.clone());
                }
                return (200, "[]".to_owned());
            }
            (
                404,
                r#"{"error":404,"reason":"not.found","detail":"not found"}"#.to_owned(),
            )
        })
        .await;

        let store = ChainCashStore::open_in_memory().unwrap();
        store.update().unwrap();
        store.notes().add_note(&parent_note).unwrap();

        let node = NodeClient::from_url_str(&base_url, "hello".to_owned(), Duration::from_secs(5))
            .unwrap();
        let state = ServerState::new(node, "hello", store, vec![]).unwrap();

        sync_notes_once(&state, &[2], &[2, 1]).await.unwrap();
        // Cached parent must remain stored when the successor's transaction is not yet available.
        assert!(state
            .store
            .notes()
            .get_by_box_id(&parent_box.box_id())
            .unwrap()
            .is_some());
    }
}
