//! Reuse decoded invocation metadata only after reading and verifying its
//! complete current bytes. Ownership and accounting are checked on every pass.
use super::*;

#[derive(Default)]
pub(super) struct Cache {
    records: BTreeMap<String, Checked>,
    storage_records: BTreeMap<String, StorageChecked>,
    pub(super) cached_meta: Option<(Vec<u8>, Meta)>,
    pub(super) cached_lane0: Option<(i64, u64, u64, u64)>,
    pub(super) cell_mut_gen: u64,
    pub(super) object_reads: std::collections::VecDeque<(String, Box<[u8]>, StoredObject, u64)>,
}

#[derive(Clone)]
struct Checked {
    exact_raw_bytes: Box<[u8]>,
    state: InvocationState,
    returned_bytes: u64,
}

#[derive(Clone)]
struct StorageChecked {
    exact_storage_bytes: Box<[u8]>,
    capacity: i64,
    lane: i64,
    slots: i64,
    state: InvocationState,
    returned_bytes: u64,
}

impl Work<'_> {
    pub(super) fn require_owned_invocations(&mut self, owned: &BTreeSet<String>) -> Result<()> {
        phase_timing::measure("store.check_invocation_ownership", || {
            self.check_owned_invocations(owned)
        })
    }

    fn check_owned_invocations(&mut self, owned: &BTreeSet<String>) -> Result<()> {
        // Stream the same durable keys in the same order as the uncached guard.
        // Pending replacements take precedence, including within a rolled-back
        // preview. A cached decode never substitutes for these fresh cell reads,
        // and every cached entry compares 100% of the exact cell bytes.
        let db = self.db;
        let mut statement = db.prepare_cached(
            "SELECT k,data,capacity,lane,slots FROM store_cells WHERE ns='invocation' ORDER BY k",
        )?;
        let mut rows = statement.query([])?;
        let mut seen = BTreeSet::new();
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let state = if let Some(cell) = self
                .pending
                .get(&("invocation".into(), id.clone()))
                .cloned()
            {
                let cached = self
                    .invocation_checks
                    .borrow()
                    .records
                    .get(&id)
                    .filter(|known| known.exact_raw_bytes.as_ref() == cell.data.as_slice())
                    .map(|known| (known.state, known.returned_bytes));
                if let Some((st, ret_bytes)) = cached {
                    self.charge_returned_bytes(ret_bytes, BudgetClass::Ordinary)?;
                    st
                } else {
                    let record: InvocationRecord = decode_json(&cell.data)?;
                    let returned_bytes = serialized_size(&record)?;
                    self.charge_returned_bytes(returned_bytes, BudgetClass::Ordinary)?;
                    if record.id != id {
                        return Err(StoreError::Corrupt("invocation identity mismatch".into()));
                    }
                    let st = record.state;
                    self.invocation_checks.borrow_mut().records.insert(
                        id.clone(),
                        Checked {
                            exact_raw_bytes: cell.data.into_boxed_slice(),
                            state: st,
                            returned_bytes,
                        },
                    );
                    st
                }
            } else {
                let val_ref = row.get_ref(1)?;
                let raw_ref = val_ref.as_blob_or_null().map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(1, val_ref.data_type(), Box::new(e))
                })?;
                let cap: i64 = row.get(2)?;
                let lane: i64 = row.get(3)?;
                let slots: i64 = row.get(4)?;
                let Some(raw_slice) = raw_ref else {
                    return Err(StoreError::TooLarge);
                };
                // Chunked manifests (`AIPRC...`) reference external rows in
                // `store_revision_chunks`, so they must always flow through
                // `Cell::from_storage` to verify every chunk blob against SQLite.
                let is_self_contained = !raw_slice.starts_with(b"AIPRC");
                let storage_hit = if is_self_contained {
                    self.invocation_checks
                        .borrow()
                        .storage_records
                        .get(&id)
                        .filter(|known| {
                            known.capacity == cap
                                && known.lane == lane
                                && known.slots == slots
                                && known.exact_storage_bytes.as_ref() == raw_slice
                        })
                        .map(|known| (known.state, known.returned_bytes))
                } else {
                    None
                };
                if let Some((st, ret_bytes)) = storage_hit {
                    self.charge_returned_bytes(ret_bytes, BudgetClass::Ordinary)?;
                    st
                } else {
                    let cell = Cell::from_storage(
                        db,
                        "invocation",
                        Some(raw_slice.to_vec()),
                        cap,
                        lane,
                        slots,
                    )?;
                    let raw_hit = self
                        .invocation_checks
                        .borrow()
                        .records
                        .get(&id)
                        .filter(|known| known.exact_raw_bytes.as_ref() == cell.data.as_slice())
                        .map(|known| (known.state, known.returned_bytes));
                    if let Some((st, ret_bytes)) = raw_hit {
                        self.charge_returned_bytes(ret_bytes, BudgetClass::Ordinary)?;
                        if is_self_contained {
                            self.invocation_checks.borrow_mut().storage_records.insert(
                                id.clone(),
                                StorageChecked {
                                    exact_storage_bytes: raw_slice.to_vec().into_boxed_slice(),
                                    capacity: cap,
                                    lane,
                                    slots,
                                    state: st,
                                    returned_bytes: ret_bytes,
                                },
                            );
                        }
                        st
                    } else {
                        let record: InvocationRecord = decode_json(&cell.data)?;
                        let returned_bytes = serialized_size(&record)?;
                        self.charge_returned_bytes(returned_bytes, BudgetClass::Ordinary)?;
                        if record.id != id {
                            return Err(StoreError::Corrupt(
                                "invocation identity mismatch".into(),
                            ));
                        }
                        let st = record.state;
                        let mut cache_mut = self.invocation_checks.borrow_mut();
                        cache_mut.records.insert(
                            id.clone(),
                            Checked {
                                exact_raw_bytes: cell.data.into_boxed_slice(),
                                state: st,
                                returned_bytes,
                            },
                        );
                        if is_self_contained {
                            cache_mut.storage_records.insert(
                                id.clone(),
                                StorageChecked {
                                    exact_storage_bytes: raw_slice.to_vec().into_boxed_slice(),
                                    capacity: cap,
                                    lane,
                                    slots,
                                    state: st,
                                    returned_bytes,
                                },
                            );
                        }
                        st
                    }
                }
            };
            let pending = owned.contains(&id)
                && matches!(state, InvocationState::Dispatched | InvocationState::Responded);
            if !pending
                && !matches!(
                    state,
                    InvocationState::Adopted | InvocationState::Failed | InvocationState::Uncertain
                )
            {
                return Err(StoreError::InvalidState(
                    "active transport or unfinished adoption requires its owner".into(),
                ));
            }
            seen.insert(id);
        }
        {
            let mut cache_mut = self.invocation_checks.borrow_mut();
            cache_mut.records.retain(|id, _| seen.contains(id));
            cache_mut.storage_records.retain(|id, _| seen.contains(id));
        }
        Ok(())
    }
}
