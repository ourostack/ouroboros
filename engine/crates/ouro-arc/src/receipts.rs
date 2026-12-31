//! Receipts a target returned while SQLite could not save them. Recovery retries the
//! receipt, never the delivery; the private file stays until the journal commit succeeds.

use crate::error::{ArcError, Result, io_err};
use crate::{ArcStore, SideEffectRecord, SideEffectStatus};
use ouro_core::private_files;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

#[derive(Clone, Serialize, Deserialize)]
struct SavedReceipt {
    key: String,
    digest: String,
    attempt: u32,
    receipt: Value,
    at_ms: u64,
    strict: bool,
    #[serde(default)]
    was_unknown: bool,
}

#[derive(Clone)]
enum PendingReceipt {
    Returned(Value, u64, Option<u32>),
    Bound(SavedReceipt),
}

#[derive(Default)]
pub(crate) struct ReceiptState {
    pending: BTreeMap<String, PendingReceipt>,
    // Kept before transport delivery, so an unreadable journal cannot erase its receipt's binding.
    pub(crate) attempts: BTreeMap<String, (String, u32)>,
}

static RECEIPTS: Mutex<BTreeMap<PathBuf, Weak<Mutex<ReceiptState>>>> = Mutex::new(BTreeMap::new());

pub(crate) fn shared_receipts(path: &std::path::Path) -> Arc<Mutex<ReceiptState>> {
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let mut stores = RECEIPTS.lock().unwrap_or_else(PoisonError::into_inner);
    stores.retain(|_, state| state.strong_count() > 0);
    if let Some(state) = stores.get(&path).and_then(Weak::upgrade) {
        return state;
    }
    let state = Arc::new(Mutex::new(ReceiptState::default()));
    stores.insert(path, Arc::downgrade(&state));
    state
}

impl ArcStore {
    pub(crate) fn receipt_mutation(&self, key: &str) -> Result<MutexGuard<'_, ReceiptState>> {
        let state = self
            .receipt_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.has_saved_receipt_in(&state, key)? {
            return Err(ArcError::Invalid {
                what: "send settlement",
                detail: "delivery returned a receipt that still needs saving".into(),
            });
        }
        Ok(state)
    }

    fn receipts_dir(&self) -> PathBuf {
        self.path().with_extension("receipts")
    }

    fn receipt_path(&self, key: &str) -> PathBuf {
        let name = format!("{:x}.json", Sha256::digest(key.as_bytes()));
        self.receipts_dir().join(name)
    }

    /// What the target returned for this attempt, even while its SQLite write is pending.
    /// Reading evidence does not settle it or consume the host's arrival notification.
    pub fn returned_receipt(&self, record: &SideEffectRecord) -> Result<Option<Value>> {
        if let Some(receipt) = &record.receipt {
            return Ok(Some(receipt.clone()));
        }
        let key = &record.idempotency_key;
        let state = self
            .receipt_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mismatch = || ArcError::Invalid {
            what: "saved receipt",
            detail: "the receipt does not belong to the current send attempt".into(),
        };
        // Another process removes the file only after committing the journal. Read
        // in that order so a concurrent flush cannot make both copies look absent.
        let saved = self.read_saved_receipt(key);
        let current = self
            .get_side_effect(key)?
            .filter(|row| row.digest == record.digest && row.attempts == record.attempts)
            .ok_or_else(mismatch)?;
        if current.receipt.is_some() {
            return Ok(current.receipt);
        }
        let saved = match saved? {
            Some(saved) => saved,
            None => match state.pending.get(key) {
                Some(PendingReceipt::Bound(saved)) => saved.clone(),
                Some(PendingReceipt::Returned(..)) => return Err(mismatch()),
                None => return Ok(None),
            },
        };
        if saved.digest != current.digest
            || saved.attempt != current.attempts
            || !(current.status == SideEffectStatus::Attempted
                || (!saved.strict && current.status == SideEffectStatus::Unknown))
        {
            return Err(mismatch());
        }
        Ok(Some(saved.receipt))
    }

    fn read_saved_receipt(&self, key: &str) -> Result<Option<SavedReceipt>> {
        let path = self.receipt_path(key);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(io_err(&path, e)),
        };
        let saved: SavedReceipt = serde_json::from_slice(&bytes)?;
        if saved.key != key {
            return Err(ArcError::Invalid {
                what: "saved receipt",
                detail: "delivery evidence has the wrong key".into(),
            });
        }
        Ok(Some(saved))
    }

    /// True even for unreadable evidence: inability to read a receipt is not permission
    /// to send its message again.
    pub fn has_saved_receipt(&self, key: &str) -> Result<bool> {
        let state = self
            .receipt_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.has_saved_receipt_in(&state, key)
    }

    pub(crate) fn has_saved_receipt_in(&self, state: &ReceiptState, key: &str) -> Result<bool> {
        if let Some(pending) = state.pending.get(key) {
            return Ok(!self.stale_unbound_receipt(key, pending));
        }
        let path = self.receipt_path(key);
        path.try_exists().map_err(|e| io_err(&path, e))
    }

    fn stale_unbound_receipt(&self, key: &str, pending: &PendingReceipt) -> bool {
        let PendingReceipt::Returned(_, _, Some(expected)) = pending else {
            return false;
        };
        matches!(self.get_side_effect(key), Ok(Some(rec))
            if rec.attempts != *expected || rec.status != SideEffectStatus::Attempted)
    }

    pub(crate) fn check_receipt_reentry(&self, state: &ReceiptState, key: &str) -> Result<()> {
        if self.has_saved_receipt_in(state, key)?
            && self
                .get_side_effect(key)?
                .is_none_or(|rec| rec.status == SideEffectStatus::Cleared)
        {
            return Err(ArcError::Invalid {
                what: "send retry",
                detail: "delivery evidence already exists for this key".into(),
            });
        }
        Ok(())
    }

    fn persist_returned_receipt(&self, receipt: SavedReceipt) -> Result<SavedReceipt> {
        let dir = self.receipts_dir();
        private_files::create_dir(&dir).map_err(|e| io_err(&dir, e))?;
        let path = self.receipt_path(&receipt.key);
        let mut temp = tempfile::NamedTempFile::new_in(&dir).map_err(|e| io_err(&dir, e))?;
        serde_json::to_writer(&mut temp, &receipt)?;
        temp.as_file().sync_all().map_err(|e| io_err(&dir, e))?;
        match temp.persist_noclobber(&path) {
            Ok(_) => {
                #[cfg(unix)]
                fs::File::open(&dir)
                    .and_then(|f| f.sync_all())
                    .map_err(|e| io_err(&dir, e))?;
                Ok(receipt)
            }
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                let earlier: SavedReceipt =
                    serde_json::from_slice(&fs::read(&path).map_err(|e| io_err(&path, e))?)?;
                if earlier.key != receipt.key
                    || earlier.digest != receipt.digest
                    || earlier.attempt != receipt.attempt
                    || earlier.strict != receipt.strict
                {
                    return Err(ArcError::Invalid {
                        what: "saved receipt",
                        detail: "a different attempt already has delivery evidence".into(),
                    });
                }
                Ok(earlier)
            }
            Err(e) => Err(io_err(&path, e.error)),
        }
    }

    fn apply_receipt(&self, saved: &SavedReceipt) -> Result<()> {
        self.commit_receipt(
            &saved.key,
            &saved.receipt,
            saved.at_ms,
            saved.strict.then_some(saved.attempt),
            Some((&saved.digest, saved.attempt)),
        )?;
        let path = self.receipt_path(&saved.key);
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(())
            }
            Err(e) => Err(io_err(&path, e)),
        }
    }

    pub(crate) fn store_receipt(
        &self,
        key: &str,
        receipt: &Value,
        now_ms: u64,
        attempt: Option<u32>,
    ) -> Result<()> {
        self.store_receipt_with_binding(key, receipt, now_ms, attempt, None, false)
            .map(|_| ())
    }

    /// Keeps the identity read before a receipt lookup, even if the journal becomes
    /// unreadable while the target is answering. Returns whether this receipt
    /// recovered an unknown delivery, so its arrival is announced only once.
    pub fn record_receipt_for(
        &self,
        record: &SideEffectRecord,
        receipt: &Value,
        now_ms: u64,
    ) -> Result<bool> {
        self.store_receipt_with_binding(
            &record.idempotency_key,
            receipt,
            now_ms,
            None,
            Some((record.digest.clone(), record.attempts)),
            record.status == SideEffectStatus::Unknown,
        )
    }

    fn store_receipt_with_binding(
        &self,
        key: &str,
        receipt: &Value,
        now_ms: u64,
        attempt: Option<u32>,
        binding: Option<(String, u32)>,
        was_unknown: bool,
    ) -> Result<bool> {
        let mut state = self
            .receipt_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let current = self.get_side_effect(key);
        if let Some(expected) = attempt
            && let Ok(Some(rec)) = &current
            && (rec.attempts != expected || rec.status != SideEffectStatus::Attempted)
        {
            return Err(ArcError::Invalid {
                what: "attempt receipt",
                detail: "the send is settled or another attempt owns it".into(),
            });
        }
        let binding = binding.or_else(|| state.attempts.get(key).cloned());
        if binding
            .as_ref()
            .is_some_and(|(_, number)| attempt.is_some_and(|expected| expected != *number))
        {
            return Err(ArcError::Invalid {
                what: "attempt receipt",
                detail: "the receipt belongs to a different attempt".into(),
            });
        }
        let pending = match binding {
            Some((digest, number)) => PendingReceipt::Bound(SavedReceipt {
                key: key.into(),
                digest,
                attempt: number,
                receipt: receipt.clone(),
                at_ms: now_ms,
                strict: attempt.is_some(),
                was_unknown: match current {
                    Ok(Some(rec)) => rec.status == SideEffectStatus::Unknown,
                    _ => was_unknown,
                },
            }),
            None => PendingReceipt::Returned(receipt.clone(), now_ms, attempt),
        };
        state.pending.entry(key.into()).or_insert(pending);
        let result = self.flush_receipt(&mut state, key);
        let recovered = matches!(state.pending.get(key),
            Some(PendingReceipt::Bound(saved)) if saved.was_unknown);
        if result.is_ok() {
            state.pending.remove(key);
            state.attempts.remove(key);
        }
        result.map(|_| recovered)
    }

    fn flush_receipt(&self, state: &mut ReceiptState, key: &str) -> Result<()> {
        let path = self.receipt_path(key);
        let on_disk = match path.try_exists() {
            Ok(found) => found,
            Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => false,
            Err(_) if matches!(state.pending.get(key), Some(PendingReceipt::Bound(_))) => false,
            Err(e) => return Err(io_err(&path, e)),
        };
        let saved = if on_disk {
            self.read_saved_receipt(key)?
                .ok_or_else(|| ArcError::NotFound {
                    kind: "saved receipt".into(),
                    id: key.into(),
                })?
        } else {
            match state.pending.get(key) {
                Some(PendingReceipt::Bound(saved)) => saved.clone(),
                Some(PendingReceipt::Returned(receipt, at_ms, attempt)) => {
                    let (digest, number, was_unknown) =
                        if let Some(binding) = state.attempts.get(key) {
                            (binding.0.clone(), binding.1, false)
                        } else {
                            let rec =
                                self.get_side_effect(key)?
                                    .ok_or_else(|| ArcError::NotFound {
                                        kind: "side_effect_journal".into(),
                                        id: key.into(),
                                    })?;
                            if rec.status == SideEffectStatus::Cleared
                                || attempt.is_some_and(|n| {
                                    n != rec.attempts || rec.status != SideEffectStatus::Attempted
                                })
                            {
                                return Err(ArcError::Invalid {
                                    what: "saved receipt",
                                    detail: "the send is settled or another attempt owns it".into(),
                                });
                            }
                            (
                                rec.digest,
                                rec.attempts,
                                rec.status == SideEffectStatus::Unknown,
                            )
                        };
                    if attempt.is_some_and(|expected| expected != number) {
                        return Err(ArcError::Invalid {
                            what: "attempt receipt",
                            detail: "the receipt belongs to a different attempt".into(),
                        });
                    }
                    SavedReceipt {
                        key: key.into(),
                        digest,
                        attempt: number,
                        receipt: receipt.clone(),
                        at_ms: *at_ms,
                        strict: attempt.is_some(),
                        was_unknown,
                    }
                }
                None => {
                    return Err(ArcError::NotFound {
                        kind: "saved receipt".into(),
                        id: key.into(),
                    });
                }
            }
        };
        state
            .pending
            .insert(key.into(), PendingReceipt::Bound(saved.clone()));
        match self.apply_receipt(&saved) {
            Ok(()) => Ok(()),
            Err(_) => {
                let saved = self.persist_returned_receipt(saved)?;
                self.apply_receipt(&saved)
            }
        }
    }

    /// Reapply each returned receipt independently. Bad evidence stays visible as an
    /// error and still bars resending its key, without blocking the other receipts.
    pub fn retry_saved_receipts(&self) -> Result<usize> {
        self.retry_saved_receipts_with(|_, _| {})
    }

    /// Calls `saved` outside the receipt lock with the previous journal and whether
    /// this receipt recovered unknown delivery, including a previous commit awaiting cleanup.
    pub fn retry_saved_receipts_with(
        &self,
        mut saved: impl FnMut(&SideEffectRecord, bool),
    ) -> Result<usize> {
        let mut state = self
            .receipt_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let dir = self.receipts_dir();
        let mut error = None;
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => Some(entries),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                None
            }
            Err(e) => {
                error = Some(io_err(&dir, e));
                None
            }
        };
        let mut count = 0;
        for entry in entries.into_iter().flatten() {
            let result = (|| {
                let path = entry.map_err(|e| io_err(&dir, e))?.path();
                if path.extension().is_none_or(|ext| ext != "json") {
                    return Ok(false);
                }
                let saved: SavedReceipt =
                    serde_json::from_slice(&fs::read(&path).map_err(|e| io_err(&path, e))?)?;
                if path != self.receipt_path(&saved.key) {
                    return Err(ArcError::Invalid {
                        what: "saved receipt",
                        detail: "delivery evidence has the wrong key".into(),
                    });
                }
                state
                    .pending
                    .entry(saved.key.clone())
                    .or_insert(PendingReceipt::Bound(saved));
                Ok(true)
            })();
            match result {
                Ok(_) => {}
                Err(e) => {
                    error.get_or_insert(e);
                }
            }
        }
        let stale: Vec<_> = state
            .pending
            .iter()
            .filter(|(key, pending)| self.stale_unbound_receipt(key, pending))
            .map(|(key, _)| key.clone())
            .collect();
        for key in stale {
            state.pending.remove(&key);
        }
        let keys: Vec<_> = state.pending.keys().cloned().collect();
        let mut recovered = Vec::new();
        for key in keys {
            let before = match self.get_side_effect(&key) {
                Ok(before) => before,
                Err(e) => {
                    error.get_or_insert(e);
                    continue;
                }
            };
            let was_unknown = before
                .as_ref()
                .is_some_and(|record| record.status == SideEffectStatus::Unknown)
                || matches!(state.pending.get(&key),
                    Some(PendingReceipt::Bound(saved)) if saved.was_unknown);
            match self.flush_receipt(&mut state, &key) {
                Ok(()) => {
                    state.pending.remove(&key);
                    state.attempts.remove(&key);
                    count += 1;
                    if let Some(before) = before {
                        recovered.push((before, was_unknown));
                    }
                }
                Err(e) => {
                    error.get_or_insert(e);
                }
            }
        }
        drop(state);
        for (record, was_unknown) in recovered {
            saved(&record, was_unknown);
        }
        error.map_or(Ok(count), Err)
    }
}
