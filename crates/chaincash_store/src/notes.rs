use std::borrow::BorrowMut;

use chaincash_offchain::note_history::NoteHistory;
use diesel::{
    associations::{Associations, GroupedBy, Identifiable},
    delete,
    deserialize::Queryable,
    prelude::Insertable,
    BelongingToDsl, ExpressionMethods, OptionalExtension, QueryDsl, RunQueryDsl, Selectable,
    SelectableHelper,
};
use ergo_lib::{
    ergo_chain_types::EcPoint,
    ergotree_ir::chain::{self, ergo_box::BoxId, token::TokenId},
};
use serde::Serialize;

use crate::{
    ergo_boxes::{ErgoBox, ErgoBoxRepository},
    schema, ConnectionPool, ConnectionType, Error,
};

#[derive(Queryable, Identifiable, Selectable, Associations, PartialEq, Serialize)]
#[diesel(belongs_to(ErgoBox, foreign_key = box_id))]
#[diesel(table_name = schema::notes)]
pub struct Note {
    pub id: i32,
    #[serde(skip)]
    box_id: i32,
    pub denomination_id: Option<i32>,
    pub identifier: String,
    pub value: i64,
    pub owner: String,
}

#[derive(Insertable)]
#[diesel(table_name = schema::notes)]
struct NewNote<'a> {
    identifier: &'a str,
    box_id: i32,
    denomination_id: Option<i32>,
    value: i64,
    owner: &'a str,
}

#[derive(Queryable, Identifiable, Selectable, Associations, PartialEq, Serialize)]
#[diesel(table_name = schema::ownership_entries)]
#[diesel(belongs_to(Note))]
pub struct OwnershipEntry {
    #[serde(skip)]
    id: i32,
    #[serde(skip)]
    note_id: i32,
    amount: i64,
    position: i64,
    reserve_nft_id: String,
    #[serde(skip)]
    signature: Vec<u8>,
}

impl TryInto<chaincash_offchain::note_history::OwnershipEntry> for OwnershipEntry {
    type Error = Box<dyn std::error::Error>;

    fn try_into(self) -> Result<chaincash_offchain::note_history::OwnershipEntry, Self::Error> {
        let signature = chaincash_offchain::note_history::Signature::try_from(&self.signature[..])?;
        // TODO: Add FromStr for TokenId and BoxId to avoid this hack
        let reserve_id = TokenId::from(BoxId::try_from(self.reserve_nft_id)?);

        Ok(chaincash_offchain::note_history::OwnershipEntry {
            reserve_id,
            amount: self.amount as u64,
            signature,
        })
    }
}

#[derive(Insertable)]
#[diesel(table_name = schema::ownership_entries)]
#[diesel(belongs_to(Note, foreign_key = note_id))]
struct NewOwnershipEntry {
    note_id: i32,
    amount: i64,
    position: i64,
    reserve_nft_id: String,
    signature: Vec<u8>,
}

/// Note with ownership entries. Used for listing notes. Unlike [`chaincash_offchain::boxes::Note`] this includes primary key to uniquely identify a Note
#[derive(Serialize)]
pub struct NoteWithHistory {
    #[serde(flatten)]
    pub note: Note,
    pub history: Vec<OwnershipEntry>,
}

pub struct NoteRepository {
    pool: ConnectionPool,
}

impl NoteRepository {
    pub(crate) fn new(pool: ConnectionPool) -> Self {
        Self { pool }
    }

    fn add_history(
        &self,
        conn: &mut ConnectionType,
        note: &Note,
        note_history: &chaincash_offchain::note_history::NoteHistory,
    ) -> Result<(), Error> {
        let ownership_entries: Vec<NewOwnershipEntry> = note_history
            .ownership_entries()
            .iter()
            .enumerate()
            .map(|(i, ownership_entry)| NewOwnershipEntry {
                note_id: note.id,
                amount: ownership_entry.amount as i64,
                position: i as i64,
                reserve_nft_id: ownership_entry.reserve_id.into(),
                signature: ownership_entry.signature.serialize(),
            })
            .collect();
        diesel::insert_into(schema::ownership_entries::table)
            .values(ownership_entries)
            .execute(conn)?;
        Ok(())
    }

    fn get_note_box_with_conn(
        conn: &mut ConnectionType,
        note_id: i32,
    ) -> Result<chaincash_offchain::boxes::Note, Error> {
        let (note, ergo_box) = schema::notes::table
            .inner_join(schema::ergo_boxes::table)
            .filter(schema::notes::id.eq(note_id))
            .select((Note::as_select(), ErgoBox::as_select()))
            .first(conn)?;
        let ownership_entries = OwnershipEntry::belonging_to(&note)
            .order_by(schema::ownership_entries::position.asc())
            .select(OwnershipEntry::as_select())
            .load(conn)?;

        let ergo_box: chain::ergo_box::ErgoBox = ergo_box
            .try_into()
            .map_err(|e| Error::Decoding(format!("ergo box: {e}")))?;
        let mut note_history = NoteHistory::new();
        for (expected_pos, ownership_entry) in ownership_entries.into_iter().enumerate() {
            if ownership_entry.position != expected_pos as i64 {
                return Err(Error::Decoding(format!(
                    "unexpected ownership entry position {}, expected {expected_pos}",
                    ownership_entry.position
                )));
            }
            let entry: chaincash_offchain::note_history::OwnershipEntry = ownership_entry
                .try_into()
                .map_err(|e| Error::Decoding(format!("ownership entry: {e}")))?;
            note_history
                .add_commitment(entry)
                .map_err(|e| Error::Decoding(format!("note history: {e}")))?;
        }

        Ok(chaincash_offchain::boxes::Note::new(
            ergo_box,
            note_history,
        )?)
    }

    /// Attempt to load a Note box from database.
    pub fn get_note_box(&self, note_id: i32) -> Result<chaincash_offchain::boxes::Note, Error> {
        let mut conn = self.pool.get()?;
        Self::get_note_box_with_conn(conn.borrow_mut(), note_id)
    }

    pub fn get_by_box_id(
        &self,
        box_id: &BoxId,
    ) -> Result<Option<(i32, chaincash_offchain::boxes::Note)>, Error> {
        let mut conn = self.pool.get()?;
        let note_id = schema::ergo_boxes::table
            .inner_join(schema::notes::table)
            .filter(schema::ergo_boxes::ergo_id.eq(&box_id.to_string()))
            .select(schema::notes::id)
            .first::<i32>(&mut conn)
            .optional()?;
        note_id
            .map(|id| Ok((id, Self::get_note_box_with_conn(&mut conn, id)?)))
            .transpose()
    }

    pub fn notes_by_pubkeys(&self, pubkeys: &[EcPoint]) -> Result<Vec<NoteWithHistory>, Error> {
        let mut conn = self.pool.get()?;
        let notes = schema::notes::table
            .filter(schema::notes::owner.eq_any(pubkeys.iter().cloned().map(String::from)))
            .order_by(schema::notes::id.asc())
            .select(Note::as_select())
            .load(conn.borrow_mut())?;
        Ok(OwnershipEntry::belonging_to(&notes)
            .order_by(schema::ownership_entries::position.asc())
            .load(conn.borrow_mut())?
            .grouped_by(&notes)
            .into_iter()
            .zip(notes)
            .map(|(history, note)| NoteWithHistory { note, history })
            .collect())
    }

    pub fn add_note(&self, note: &chaincash_offchain::boxes::Note) -> Result<Note, Error> {
        let mut conn = self.pool.get()?;
        conn.immediate_transaction(|conn| {
            let ergo_box = note.ergo_box();
            if let Some(existing_note) = schema::notes::table
                .inner_join(schema::ergo_boxes::table)
                .filter(schema::ergo_boxes::ergo_id.eq(ergo_box.box_id().to_string()))
                .select(Note::as_select())
                .first::<Note>(conn)
                .optional()?
            {
                return Ok(existing_note);
            }
            let created_box = ErgoBoxRepository::add_with_conn(conn, ergo_box)?;
            let new_note = NewNote {
                identifier: &String::from(note.note_id),
                box_id: created_box.id,
                denomination_id: None,
                value: note.amount.into(),
                owner: &note.owner.to_string(),
            };
            let inserted_note = diesel::insert_into(schema::notes::table)
                .values(&new_note)
                .returning(Note::as_returning())
                .get_result(conn)?;
            self.add_history(conn, &inserted_note, &note.history)?;
            Ok(inserted_note)
        })
    }

    pub fn delete_note(&self, note_id: i32) -> Result<(), Error> {
        let mut conn = self.pool.get()?;
        conn.immediate_transaction(|conn| {
            let box_id = schema::notes::table
                .inner_join(schema::ergo_boxes::table)
                .filter(schema::notes::id.eq(note_id))
                .select(schema::ergo_boxes::id)
                .first::<i32>(conn)?;

            // Delete box id. This will delete note and its ownership entries as well (cascade delete)
            diesel::delete(schema::ergo_boxes::table)
                .filter(schema::ergo_boxes::id.eq(box_id))
                .execute(conn)?;
            Ok(())
        })
    }

    /// Delete boxes that are not in latest scan (spent)
    pub fn delete_not_in(&self, ids: impl Iterator<Item = BoxId>) -> Result<Vec<String>, Error> {
        let mut conn = self.pool.get()?;
        let ids: Vec<String> = ids.map(|id| id.to_string()).collect();
        conn.immediate_transaction(|conn| {
            let spent_boxes = schema::notes::table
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
    use chaincash_offchain::{
        boxes::Note as OffchainNote,
        note_history::{NoteHistory, OwnershipEntry as OffchainOwnershipEntry, Signature},
    };
    use diesel::{QueryDsl, RunQueryDsl, SelectableHelper};
    use ergo_lib::{
        chain::ergo_box::box_builder::ErgoBoxCandidateBuilder,
        ergo_chain_types::{ec_point::generator, Digest32, EcPoint},
        ergotree_ir::{
            chain::{
                address::Address,
                ergo_box::{box_value::BoxValue, ErgoBox, NonMandatoryRegisterId},
                token::{Token, TokenAmount, TokenId},
                tx_id::TxId,
            },
            serialization::SigmaSerializable,
            sigma_protocol::sigma_boolean::ProveDlog,
        },
    };

    use super::{NewNote, NewOwnershipEntry, Note};
    use crate::{ergo_boxes::ErgoBoxRepository, schema, ChainCashStore, Update};

    fn dummy_signature(scalar_byte: u8) -> Signature {
        let mut bytes = generator().sigma_serialize_bytes().unwrap();
        let mut z = [0u8; 32];
        z[31] = scalar_byte;
        bytes.extend_from_slice(&z);
        Signature::try_from(&bytes[..]).unwrap()
    }

    fn make_note(
        owner: EcPoint,
        note_token_byte: u8,
        tx_byte: u8,
        commitments: Vec<(u8, u64, u8)>,
    ) -> OffchainNote {
        let mut history = NoteHistory::new();
        for (reserve_byte, amount, sig_byte) in commitments {
            history
                .add_commitment(OffchainOwnershipEntry {
                    reserve_id: TokenId::from(Digest32::from([reserve_byte; 32])),
                    amount,
                    signature: dummy_signature(sig_byte),
                })
                .unwrap();
        }

        let script = Address::P2Pk(ProveDlog::new(owner.clone()))
            .script()
            .unwrap();
        let mut builder = ErgoBoxCandidateBuilder::new(BoxValue::SAFE_USER_MIN, script, 100);
        builder.add_token(Token {
            token_id: TokenId::from(Digest32::from([note_token_byte; 32])),
            amount: TokenAmount::try_from(1000).unwrap(),
        });
        builder.set_register_value(NonMandatoryRegisterId::R4, history.to_avltree().into());
        builder.set_register_value(NonMandatoryRegisterId::R5, owner.into());
        builder.set_register_value(
            NonMandatoryRegisterId::R6,
            (history.ownership_entries().len() as i64).into(),
        );
        let candidate = builder.build().unwrap();
        let ergo_box =
            ErgoBox::from_box_candidate(&candidate, TxId(Digest32::from([tx_byte; 32])), 0)
                .unwrap();
        OffchainNote::new(ergo_box, history).unwrap()
    }

    #[test]
    fn get_note_box_orders_ownership_entries_by_position() {
        let store = ChainCashStore::open_in_memory().unwrap();
        store.update().unwrap();

        let owner = generator();
        let note = make_note(
            owner,
            0xaa,
            0x01,
            vec![(0x11, 1000, 1), (0x22, 1000, 2), (0x33, 500, 3)],
        );

        // Insert note and ownership entries in reverse position order so rowid order != position order.
        let note_id = {
            let mut conn = store.pool.get().unwrap();
            let created_box = ErgoBoxRepository::add_with_conn(&mut conn, note.ergo_box()).unwrap();
            let inserted_note: Note = diesel::insert_into(schema::notes::table)
                .values(NewNote {
                    identifier: &String::from(note.note_id),
                    box_id: created_box.id,
                    denomination_id: None,
                    value: note.amount.into(),
                    owner: &note.owner.to_string(),
                })
                .returning(Note::as_returning())
                .get_result(&mut conn)
                .unwrap();

            let reversed_entries: Vec<NewOwnershipEntry> = note
                .history
                .ownership_entries()
                .iter()
                .enumerate()
                .rev()
                .map(|(i, entry)| NewOwnershipEntry {
                    note_id: inserted_note.id,
                    amount: entry.amount as i64,
                    position: i as i64,
                    reserve_nft_id: entry.reserve_id.into(),
                    signature: entry.signature.serialize(),
                })
                .collect();
            diesel::insert_into(schema::ownership_entries::table)
                .values(reversed_entries)
                .execute(&mut conn)
                .unwrap();
            inserted_note.id
        };

        let loaded = store.notes().get_note_box(note_id).unwrap();
        assert_eq!(loaded.ergo_box().box_id(), note.ergo_box().box_id());
        assert_eq!(loaded.history.digest(), note.history.digest());
        assert_eq!(loaded.history.ownership_entries().len(), 3);
        assert_eq!(
            loaded.history.ownership_entries()[0].reserve_id,
            note.history.ownership_entries()[0].reserve_id
        );
        assert_eq!(
            loaded.history.ownership_entries()[2].reserve_id,
            note.history.ownership_entries()[2].reserve_id
        );

        let (found_id, loaded_by_box_id) = store
            .notes()
            .get_by_box_id(&note.ergo_box().box_id())
            .unwrap()
            .unwrap();
        assert_eq!(found_id, note_id);
        assert_eq!(loaded_by_box_id.history.digest(), note.history.digest());
    }

    #[test]
    fn add_note_is_idempotent_and_deletes_are_atomic() {
        let store = ChainCashStore::open_in_memory().unwrap();
        store.update().unwrap();

        let owner = generator();
        let n1 = make_note(owner.clone(), 0xbb, 0x11, vec![(0x44, 1000, 1)]);
        let n2 = make_note(owner.clone(), 0xcc, 0x22, vec![(0x55, 1000, 2)]);

        let first = store.notes().add_note(&n1).unwrap();
        let dup = store.notes().add_note(&n1).unwrap();
        assert_eq!(first.id, dup.id);

        let second = store.notes().add_note(&n2).unwrap();
        let listed = store.notes().notes_by_pubkeys(&[owner]).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].note.id, first.id);
        assert_eq!(listed[1].note.id, second.id);

        let pruned = store
            .notes()
            .delete_not_in(std::iter::once(n2.ergo_box().box_id()))
            .unwrap();
        assert_eq!(pruned, vec![n1.ergo_box().box_id().to_string()]);
        assert!(store
            .notes()
            .get_by_box_id(&n1.ergo_box().box_id())
            .unwrap()
            .is_none());

        store.notes().delete_note(second.id).unwrap();
        let mut conn = store.pool.get().unwrap();
        let remaining_entries: i64 = schema::ownership_entries::table
            .count()
            .get_result(&mut conn)
            .unwrap();
        assert_eq!(remaining_entries, 0);
    }
}
