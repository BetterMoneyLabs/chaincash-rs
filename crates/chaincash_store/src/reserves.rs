use crate::ergo_boxes::ErgoBox;
use crate::ergo_boxes::ErgoBoxRepository;
use crate::schema;
use crate::ConnectionPool;
use crate::Error;
use chaincash_offchain::boxes::ReserveBoxSpec;
use diesel::dsl::delete;
use diesel::prelude::*;
use ergo_lib::ergo_chain_types::EcPoint;
use ergo_lib::ergotree_ir::chain;
use ergo_lib::ergotree_ir::chain::ergo_box::BoxId;
use ergo_lib::ergotree_ir::chain::token::TokenId;

#[derive(Queryable, Selectable, Associations)]
#[diesel(belongs_to(ErgoBox, foreign_key = box_id))]
#[diesel(table_name = schema::reserves)]
pub struct Reserve {
    pub id: i32,
    pub box_id: i32,
    pub denomination_id: Option<i32>,
    /// NFT ID that uniquely identifies this reserve.
    pub identifier: String,
    /// Owner of the reserve, GE encoded as hex string.
    pub owner: String,
}

#[derive(Insertable)]
#[diesel(table_name = schema::reserves)]
pub struct NewReserve<'a> {
    pub box_id: i32,
    pub denomination_id: Option<i32>,
    pub identifier: &'a str,
    pub owner: &'a str,
}

pub struct ReserveRepository {
    pool: ConnectionPool,
}

impl ReserveRepository {
    pub(crate) fn new(pool: ConnectionPool) -> Self {
        Self { pool }
    }

    pub fn add_or_update(&self, reserve_box: &ReserveBoxSpec) -> Result<Reserve, Error> {
        let mut conn = self.pool.get()?;
        let identifier = String::from(reserve_box.identifier);
        let ergo_box = reserve_box.ergo_box();
        let ergo_box_id = ergo_box.box_id().to_string();
        let owner = reserve_box.owner.to_string();

        conn.immediate_transaction(|conn| {
            let existing = schema::reserves::table
                .inner_join(schema::ergo_boxes::table)
                .filter(schema::reserves::identifier.eq(&identifier))
                .select((Reserve::as_select(), ErgoBox::as_select()))
                .first::<(Reserve, ErgoBox)>(conn)
                .optional()?;

            if let Some((existing_reserve, existing_box)) = existing {
                if existing_box.ergo_id == ergo_box_id {
                    return Ok(existing_reserve);
                }
                diesel::delete(schema::ergo_boxes::table)
                    .filter(schema::ergo_boxes::id.eq(existing_box.id))
                    .execute(conn)?;
            }

            let created_box = ErgoBoxRepository::add_with_conn(conn, ergo_box)?;
            let new_reserve = NewReserve {
                box_id: created_box.id,
                denomination_id: None, // TODO, allow setting different denominations, should be auto detected by inspecting the ErgoBox
                owner: &owner,
                identifier: &identifier,
            };
            let query = diesel::insert_into(schema::reserves::table)
                .values(&new_reserve)
                .returning(Reserve::as_returning());
            Ok(query.get_result(conn)?)
        })
    }

    pub fn get_reserve_by_identifier(&self, identifier: &TokenId) -> Result<ReserveBoxSpec, Error> {
        let mut conn = self.pool.get()?;
        let ergo_box = schema::reserves::table
            .filter(schema::reserves::identifier.eq(String::from(*identifier)))
            .inner_join(schema::ergo_boxes::table)
            .select(ErgoBox::as_select())
            .first(&mut conn)?;
        Ok(ReserveBoxSpec::try_from(
            &chain::ergo_box::ErgoBox::try_from(ergo_box)
                .expect("Failed to parse ErgoBox from database"),
        )
        .expect("Failed to parse ReserveBoxSpec from database"))
    }

    pub fn reserve_boxes_by_pubkeys(
        &self,
        pubkeys: &[EcPoint],
    ) -> Result<Vec<ReserveBoxSpec>, Error> {
        let mut conn = self.pool.get()?;
        let join = schema::reserves::table
            .inner_join(schema::ergo_boxes::table)
            .filter(schema::reserves::owner.eq_any(pubkeys.iter().cloned().map(String::from)))
            .order_by(schema::reserves::id.asc())
            .select((Reserve::as_select(), ErgoBox::as_select()))
            .load::<(Reserve, ErgoBox)>(&mut conn)?;
        // Panic here if parsing ReserveBox from database fails
        Ok(join
            .into_iter()
            .map(|(_, ergo_box)| {
                ReserveBoxSpec::try_from(&chain::ergo_box::ErgoBox::try_from(ergo_box)?)
                    .map_err(Into::into)
            })
            .collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()
            .expect("Failed to parse ReserveBoxSpec from database"))
    }

    /// Delete boxes that are not in latest scan (spent)
    pub fn delete_not_in(&self, ids: impl Iterator<Item = BoxId>) -> Result<Vec<String>, Error> {
        let mut conn = self.pool.get()?;
        let ids: Vec<String> = ids.map(|id| id.to_string()).collect();
        conn.immediate_transaction(|conn| {
            let spent_boxes = schema::reserves::table
                .inner_join(schema::ergo_boxes::table)
                .filter(diesel::dsl::not(schema::ergo_boxes::ergo_id.eq_any(&ids)))
                .select(schema::ergo_boxes::id)
                .into_boxed();
            let query = delete(schema::ergo_boxes::table)
                .filter(schema::ergo_boxes::id.eq_any(spent_boxes))
                .returning(schema::ergo_boxes::ergo_id);
            query.load(conn).map_err(Into::into)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;
    use std::time::{SystemTime, UNIX_EPOCH};

    use chaincash_offchain::boxes::ReserveBoxSpec;
    use ergo_lib::{
        chain::ergo_box::box_builder::ErgoBoxCandidateBuilder,
        ergo_chain_types::{ec_point::generator, Digest32, EcPoint},
        ergotree_ir::chain::{
            address::Address,
            ergo_box::{box_value::BoxValue, ErgoBox, NonMandatoryRegisterId},
            token::{Token, TokenAmount, TokenId},
            tx_id::TxId,
        },
        ergotree_ir::sigma_protocol::sigma_boolean::ProveDlog,
    };

    use crate::{ChainCashStore, Update};

    fn make_reserve(owner: EcPoint, token_byte: u8, value: u64, tx_byte: u8) -> ReserveBoxSpec {
        let script = Address::P2Pk(ProveDlog::new(owner.clone()))
            .script()
            .unwrap();
        let mut builder = ErgoBoxCandidateBuilder::new(BoxValue::new(value).unwrap(), script, 100);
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

    #[test]
    fn add_or_update_skips_rewrite_when_unchanged_and_replaces_when_updated() {
        let store = ChainCashStore::open_in_memory().unwrap();
        store.update().unwrap();

        let owner = generator();
        let r1 = make_reserve(owner.clone(), 0x11, 2_000_000_000, 0x01);
        let sentinel = make_reserve(owner.clone(), 0x12, 1_500_000_000, 0x03);
        let first = store.reserves().add_or_update(&r1).unwrap();
        store.reserves().add_or_update(&sentinel).unwrap();

        let repeated = store.reserves().add_or_update(&r1).unwrap();
        assert_eq!(first.id, repeated.id);
        assert_eq!(first.box_id, repeated.box_id);

        let r2 = make_reserve(owner, 0x11, 3_000_000_000, 0x02);
        let updated = store.reserves().add_or_update(&r2).unwrap();
        assert_ne!(first.box_id, updated.box_id);
        assert!(store.ergo_boxes().get_by_id(r1.box_id()).unwrap().is_none());
        assert!(store.ergo_boxes().get_by_id(r2.box_id()).unwrap().is_some());

        let fetched = store
            .reserves()
            .get_reserve_by_identifier(&r1.identifier)
            .unwrap();
        assert_eq!(fetched.box_id(), r2.box_id());
        assert_eq!(*fetched.ergo_box().value.as_u64(), 3_000_000_000);
    }

    #[test]
    fn add_or_update_is_atomic_under_concurrent_readers_and_writers() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db_path = std::env::temp_dir().join(format!(
            "chaincash_reserves_concurrent_{}_{}.sqlite",
            std::process::id(),
            nanos
        ));
        let db_url = db_path.to_string_lossy().to_string();

        let store = Arc::new(ChainCashStore::open(&db_url).unwrap());
        store.update().unwrap();

        let owner = generator();
        let r1 = Arc::new(make_reserve(owner.clone(), 0x22, 2_000_000_000, 0x10));
        let r2 = Arc::new(make_reserve(owner, 0x22, 4_000_000_000, 0x20));
        store.reserves().add_or_update(&r1).unwrap();

        let mut handles = Vec::new();
        for writer_idx in 0..2 {
            let store = Arc::clone(&store);
            let r1 = Arc::clone(&r1);
            let r2 = Arc::clone(&r2);
            handles.push(thread::spawn(move || {
                for step in 0..40 {
                    let target = if (step + writer_idx) % 2 == 0 {
                        &r1
                    } else {
                        &r2
                    };
                    store.reserves().add_or_update(target).unwrap();
                }
            }));
        }

        for _ in 0..2 {
            let store = Arc::clone(&store);
            let id = r1.identifier;
            let b1 = r1.box_id();
            let b2 = r2.box_id();
            handles.push(thread::spawn(move || {
                for _ in 0..80 {
                    let found = store.reserves().get_reserve_by_identifier(&id).unwrap();
                    assert!(found.box_id() == b1 || found.box_id() == b2);
                }
            }));
        }

        for handle in handles {
            handle.join().unwrap();
        }
        drop(store);

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(format!("{db_url}-wal"));
        let _ = std::fs::remove_file(format!("{db_url}-shm"));
    }

    #[test]
    fn reserve_boxes_by_pubkeys_ordered_and_delete_not_in_prunes() {
        let store = ChainCashStore::open_in_memory().unwrap();
        store.update().unwrap();

        let owner = generator();
        let r1 = make_reserve(owner.clone(), 0x31, 1_500_000_000, 0x31);
        let r2 = make_reserve(owner.clone(), 0x32, 2_500_000_000, 0x32);
        store.reserves().add_or_update(&r1).unwrap();
        store.reserves().add_or_update(&r2).unwrap();

        let listed = store
            .reserves()
            .reserve_boxes_by_pubkeys(std::slice::from_ref(&owner))
            .unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].box_id(), r1.box_id());
        assert_eq!(listed[1].box_id(), r2.box_id());

        let deleted = store
            .reserves()
            .delete_not_in(std::iter::once(r2.box_id()))
            .unwrap();
        assert_eq!(deleted, vec![r1.box_id().to_string()]);

        let remaining = store.reserves().reserve_boxes_by_pubkeys(&[owner]).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].box_id(), r2.box_id());
    }
}
