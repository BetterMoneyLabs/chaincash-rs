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
        // In one transaction, so that the old box is only removed together with adding the new one
        conn.immediate_transaction(|conn| {
            let old_box = schema::reserves::table
                .filter(schema::reserves::identifier.eq(String::from(reserve_box.identifier)))
                .select(schema::reserves::box_id)
                .first::<i32>(conn)
                .optional()?;
            if let Some(old_box_id) = old_box {
                diesel::delete(schema::ergo_boxes::table)
                    .filter(schema::ergo_boxes::id.eq(old_box_id))
                    .execute(conn)?;
            }
            let ergo_box = reserve_box.ergo_box();
            let created_box = ErgoBoxRepository::add_with_conn(conn, ergo_box)?;
            let new_reserve = NewReserve {
                box_id: created_box.id,
                denomination_id: None, // TODO, allow setting different denominations, should be auto detected by inspecting the ErgoBox
                owner: &reserve_box.owner.to_string(),
                identifier: &String::from(reserve_box.identifier),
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
        let ids = ids.map(|id| id.to_string());
        let spent_boxes = schema::reserves::table
            .inner_join(schema::ergo_boxes::table)
            .filter(diesel::dsl::not(schema::ergo_boxes::ergo_id.eq_any(ids)))
            .select(schema::ergo_boxes::id)
            .into_boxed();
        let query = delete(schema::ergo_boxes::table)
            .filter(schema::ergo_boxes::id.eq_any(spent_boxes))
            .returning(schema::ergo_boxes::ergo_id);
        query.load(&mut conn).map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ChainCashStore, Update};
    use diesel::connection::SimpleConnection;
    use ergo_lib::{
        chain::{ergo_box::box_builder::ErgoBoxCandidateBuilder, transaction::TxId},
        ergo_chain_types::ec_point::generator,
        ergotree_ir::{
            chain::{
                address::Address,
                ergo_box::{box_value::BoxValue, NonMandatoryRegisterId},
                token::Token,
            },
            sigma_protocol::sigma_boolean::ProveDlog,
        },
    };

    fn reserve(value: u64) -> ReserveBoxSpec {
        let owner = generator();
        let script = Address::P2Pk(ProveDlog::new(owner.clone())).script();
        let value = BoxValue::new(value).unwrap();
        let mut candidate = ErgoBoxCandidateBuilder::new(value, script.unwrap(), 0);
        candidate.set_register_value(NonMandatoryRegisterId::R4, owner.into());
        candidate.add_token(Token {
            token_id: TokenId::from(BoxId::zero()),
            amount: 1.try_into().unwrap(),
        });
        let candidate = candidate.build().unwrap();
        let ergo_box = chain::ergo_box::ErgoBox::from_box_candidate(&candidate, TxId::zero(), 0);
        ReserveBoxSpec::try_from(&ergo_box.unwrap()).unwrap()
    }

    #[test]
    fn failed_update_keeps_the_stored_reserve() {
        // Unlike ":memory:", this database is shared by all connections of the pool
        let url = "file:failed_reserve_update?mode=memory&cache=shared";
        let store = ChainCashStore::open(url).unwrap();
        store.update().unwrap();
        let stored_box_id = |reserve: &ReserveBoxSpec| {
            let stored = store
                .reserves()
                .get_reserve_by_identifier(&reserve.identifier);
            stored.unwrap().box_id()
        };

        let (first, second) = (reserve(1_000_000_000), reserve(2_000_000_000));
        store.reserves().add_or_update(&first).unwrap();
        store.reserves().add_or_update(&second).unwrap();
        assert_eq!(stored_box_id(&second), second.box_id());

        let refuse_reserves = "CREATE TRIGGER refuse_reserves BEFORE INSERT ON reserves
            BEGIN SELECT RAISE(ABORT, 'refused'); END;";
        store
            .pool
            .get()
            .unwrap()
            .batch_execute(refuse_reserves)
            .unwrap();
        assert!(store.reserves().add_or_update(&first).is_err());
        assert_eq!(stored_box_id(&second), second.box_id());
    }
}
