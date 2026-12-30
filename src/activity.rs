use std::{
    collections::HashSet,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{BufRead, BufReader, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{config, push::Receipt};

const QUEUE_LIMIT: usize = 1024;
const PEER_LIMIT: usize = 256;
const EVENT_AGE: u64 = 7 * 86_400;
const RECEIPT_AGE: u64 = 30 * 86_400;
const MAX_BYTES: u64 = 5 * 1024 * 1024;
const MAX_SNAPSHOT: u64 = 128 * 1024;
// Reserve space for both the live snapshot and one staged replacement, including
// when an unreleased build left activity segments on disk.
const LEGACY_BYTES: u64 = MAX_BYTES - 2 * MAX_SNAPSHOT - 4096;
const MAX_SEGMENT: u64 = 256 * 1024;
const SEGMENT_SECONDS: u64 = 15 * 60;
pub(crate) const MAX_RECORD: usize = 8192;
const SPOOL_SLOTS: usize = 64;
const RECEIPT_BYTES: u64 = MAX_BYTES - (2 * SPOOL_SLOTS * MAX_RECORD) as u64;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionStatus {
    Admitted,
    Denied,
    Unavailable,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RecentPeer {
    pub id: String,
    pub time: u64,
    pub peer: String,
    pub status: ConnectionStatus,
    pub count: u64,
    #[serde(default)]
    observed: u64,
}

#[derive(Default)]
pub struct History {
    pub peers: Vec<RecentPeer>,
    pub receipts: Vec<Receipt>,
    pub dropped: u64,
}

#[derive(Default, Deserialize, Serialize)]
pub struct Recent {
    pub peers: Vec<RecentPeer>,
    pub dropped: u64,
    cleared: u64,
}

impl Recent {
    fn expire(&mut self, time: u64) -> bool {
        let count = self.peers.len();
        self.peers
            .retain(|peer| peer.time >= time.saturating_sub(EVENT_AGE));
        self.peers.len() != count
    }

    fn record(&mut self, handshake: Handshake) {
        let Handshake {
            peer,
            status,
            observed,
        } = handshake;
        if observed <= self.cleared {
            return;
        }
        let mut id = None;
        let mut count = 1u64;
        if let Some(index) = self.peers.iter().position(|row| row.peer == peer) {
            let row = &mut self.peers[index];
            // A second worker may have persisted a newer result while this one queued.
            if row.observed > observed {
                row.count = row.count.saturating_add(1);
                if row.status == ConnectionStatus::Denied && row.status != status {
                    // A queued status transition can invalidate a previously seen denial.
                    row.id = operation_id();
                }
                return;
            }
            let row = self.peers.remove(index);
            count = row.count.saturating_add(1);
            if row.status == status {
                id = Some(row.id);
            }
        }
        let index = self.peers.partition_point(|row| row.observed > observed);
        self.peers.insert(
            index,
            RecentPeer {
                id: id.unwrap_or_else(operation_id),
                time: observed / 1_000_000_000,
                peer,
                status,
                count,
                observed,
            },
        );
        self.peers.truncate(PEER_LIMIT);
    }
}

pub fn now() -> u64 {
    since_epoch().as_secs()
}

fn since_epoch() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

fn clock_ns() -> u64 {
    u64::try_from(since_epoch().as_nanos()).unwrap_or(u64::MAX)
}

pub fn operation_id() -> String {
    iroh::SecretKey::generate().public().to_string()
}

struct Handshake {
    peer: String,
    status: ConnectionStatus,
    observed: u64,
}

impl Handshake {
    fn new(peer: String, status: ConnectionStatus) -> Self {
        Self {
            peer,
            status,
            observed: clock_ns(),
        }
    }
}

enum Message {
    Handshake(Handshake),
    Finish,
}

#[derive(Clone)]
pub struct Activity {
    sender: SyncSender<Message>,
    dropped: Arc<AtomicU64>,
    worker: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl Activity {
    pub fn start() -> Self {
        let (sender, receiver) = mpsc::sync_channel(QUEUE_LIMIT);
        let dropped = Arc::new(AtomicU64::new(0));
        let failures = dropped.clone();
        let started = clock_ns();
        let worker = std::thread::Builder::new()
            .name("git-peer-activity".into())
            .spawn(move || {
                if worker(receiver, &failures, started).is_err() {
                    eprintln!("git peer activity storage is unavailable");
                }
            })
            .ok();
        Self {
            sender,
            dropped,
            worker: Arc::new(Mutex::new(worker)),
        }
    }

    pub fn connection(&self, peer: String, status: ConnectionStatus) {
        if self
            .sender
            .try_send(Message::Handshake(Handshake::new(peer, status)))
            .is_err()
        {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub async fn finish(self) {
        let _ = tokio::task::spawn_blocking(move || {
            let _ = self.sender.send(Message::Finish);
            if let Some(worker) = self.worker.lock().ok().and_then(|mut slot| slot.take()) {
                let _ = worker.join();
            }
        })
        .await;
    }
}

fn worker(receiver: Receiver<Message>, dropped: &AtomicU64, started: u64) -> Result<()> {
    let store = Store::open()?;
    if store.expire_old().is_err() {
        eprintln!("git peer activity retention could not be enforced");
    }
    let mut last_expiry = Instant::now();
    let mut last_import = Instant::now();
    let mut last_flush = started;
    let mut reported_failure = false;
    let mut receipt_import_failed = false;
    loop {
        let mut batch = Vec::new();
        let mut finish = false;
        match receiver.recv_timeout(Duration::from_secs(2)) {
            Ok(Message::Handshake(handshake)) => batch.push(handshake),
            Ok(Message::Finish) | Err(mpsc::RecvTimeoutError::Disconnected) => finish = true,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if !batch.is_empty() {
            let gather_until = Instant::now() + Duration::from_millis(250);
            while !finish && batch.len() < 64 {
                match receiver.recv_timeout(gather_until.saturating_duration_since(Instant::now()))
                {
                    Ok(Message::Handshake(handshake)) => batch.push(handshake),
                    Ok(Message::Finish) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                        finish = true
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => break,
                }
            }
        }
        let flushed = clock_ns();
        let lost = dropped.swap(0, Ordering::Relaxed);
        if !batch.is_empty() || lost != 0 {
            let attempted = batch.len() as u64;
            match store.write_connections(batch, lost, last_flush) {
                Ok(()) => {
                    reported_failure = false;
                    last_flush = flushed;
                }
                Err(_) => {
                    dropped.fetch_add(lost.saturating_add(attempted), Ordering::Relaxed);
                    if !reported_failure {
                        eprintln!("git peer activity could not be saved");
                        reported_failure = true;
                    }
                }
            }
        } else {
            last_flush = flushed;
        }
        if finish || last_import.elapsed() >= Duration::from_secs(2) {
            let failed = store.import_receipts().is_err();
            if failed && !receipt_import_failed {
                eprintln!("git peer could not archive some push receipts");
            }
            receipt_import_failed = failed;
            last_import = Instant::now();
        }
        if last_expiry.elapsed() >= Duration::from_secs(SEGMENT_SECONDS) {
            let _ = store.expire_old();
            last_expiry = Instant::now();
        }
        if finish {
            return Ok(());
        }
    }
}

struct Store {
    root: PathBuf,
    events: PathBuf,
    receipts: PathBuf,
    spool: PathBuf,
}

impl Store {
    fn open() -> Result<Self> {
        Self::at(config::ensure_data_dir()?.join("activity"))
    }

    fn at(root: PathBuf) -> Result<Self> {
        let events = root.join("events");
        let receipts = root.join("receipts");
        let spool = root.join("spool");
        ensure_private_storage(&root)?;
        ensure_private_storage(&receipts)?;
        Ok(Self {
            root,
            events,
            receipts,
            spool,
        })
    }

    fn lock(&self) -> Result<File> {
        let file = open_private(&self.root.join("store.lock"), true)?;
        fs2::FileExt::lock_exclusive(&file)?;
        Ok(file)
    }

    fn load_recent(&self) -> Result<Recent> {
        match open_private(&self.root.join("recent.json"), false) {
            Ok(file) => {
                ensure!(
                    file.metadata()?.len() <= MAX_SNAPSHOT,
                    "recent peer list exceeds its size limit"
                );
                let recent: Recent = serde_json::from_reader(file)?;
                let mut keys = HashSet::new();
                ensure!(
                    recent.peers.len() <= PEER_LIMIT
                        && recent.peers.iter().all(|row| {
                            valid_id(&row.id)
                                && keys.insert(&row.peer)
                                && row.count != 0
                                && config::canonical_key(&row.peer).is_ok_and(|key| key == row.peer)
                        }),
                    "invalid recent peer list"
                );
                Ok(recent)
            }
            Err(error) if missing(&error) => Ok(Recent::default()),
            Err(error) => Err(error),
        }
    }

    fn save_recent(&self, recent: &Recent) -> Result<()> {
        let bytes = serde_json::to_vec(recent)?;
        ensure!(
            bytes.len() as u64 <= MAX_SNAPSHOT,
            "recent peer list exceeds its size limit"
        );
        let path = self.root.join("recent.json");
        match open_private(&path, false) {
            Ok(_) => {}
            Err(error) if missing(&error) => {}
            Err(error) => return Err(error),
        }
        let staging = self.root.join("recent.tmp");
        remove_private(&staging)?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staging)?;
        let result = file
            .write_all(&bytes)
            .and_then(|()| fs::rename(&staging, path));
        if result.is_err() {
            let _ = fs::remove_file(staging);
        }
        result?;
        Ok(())
    }

    fn legacy_segments(&self) -> Result<Vec<Segment>> {
        match ensure_private_dir(&self.events) {
            Ok(()) => segments(&self.events),
            Err(error) if missing(&error) => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    fn expire_old(&self) -> Result<()> {
        let _lock = self.lock()?;
        let time = now();
        expire(
            &mut segments(&self.receipts)?,
            time.saturating_sub(RECEIPT_AGE),
        )?;
        let mut legacy = self.legacy_segments()?;
        expire(&mut legacy, time.saturating_sub(EVENT_AGE))?;
        trim(&mut legacy, LEGACY_BYTES)?;
        remove_private(&self.root.join("recent.tmp"))?;
        let mut recent = self.load_recent()?;
        if recent.expire(time) {
            self.save_recent(&recent)?;
        }
        Ok(())
    }

    fn clear_events(&self) -> Result<()> {
        let _lock = self.lock()?;
        let legacy = self.legacy_segments()?;
        self.save_recent(&Recent {
            cleared: clock_ns(),
            ..Recent::default()
        })?;
        for segment in legacy {
            fs::remove_file(segment.path)?;
        }
        remove_private(&self.root.join("counters.json"))
    }

    fn write_connections(
        &self,
        batch: Vec<Handshake>,
        dropped: u64,
        last_flush: u64,
    ) -> Result<()> {
        let _lock = self.lock()?;
        let mut recent = self.load_recent()?;
        // Drop the pre-clear interval's loss counter along with its queued rows.
        if last_flush > recent.cleared {
            recent.dropped = recent.dropped.saturating_add(dropped);
        }
        let time = now();
        recent.expire(time);
        for handshake in batch {
            if handshake.observed / 1_000_000_000 >= time.saturating_sub(EVENT_AGE) {
                recent.record(handshake);
            }
        }
        self.save_recent(&recent)
    }

    fn import_receipts(&self) -> Result<()> {
        let _lock = self.lock()?;
        self.import_locked()
    }

    fn import_locked(&self) -> Result<()> {
        ensure_private_storage(&self.spool)?;
        let mut result = Ok(());
        for seat in 0..SPOOL_SLOTS {
            if let Err(error) = self.import_slot(seat) {
                result = Err(error);
            }
        }
        result
    }

    fn import_slot(&self, seat: usize) -> Result<()> {
        let path = self.spool.join(format!("{seat:02}.json"));
        let staging = self.spool.join(format!("{seat:02}.tmp"));
        if staging.symlink_metadata().is_ok_and(|metadata| {
            metadata.is_file()
                && private(&metadata)
                && metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.elapsed().ok())
                    .is_some_and(|age| age >= Duration::from_secs(3600))
        }) {
            let _ = fs::remove_file(staging);
        }
        let file = match open_private(&path, false) {
            Ok(file) => file,
            Err(error) if missing(&error) => return Ok(()),
            Err(error) => return Err(error),
        };
        ensure!(
            file.metadata()?.len() <= MAX_RECORD as u64,
            "oversize pending receipt"
        );
        let receipt: Receipt = match serde_json::from_reader(file) {
            Ok(receipt) => receipt,
            Err(error) => {
                // A published partial or malformed JSON file cannot become a receipt.
                // Keep files with read or schema errors for recovery.
                if error.is_syntax() || error.is_eof() {
                    fs::remove_file(path)?;
                }
                return Err(error.into());
            }
        };
        append_receipt(&self.receipts, &receipt, now())?;
        fs::remove_file(path)?;
        Ok(())
    }
}

fn private(metadata: &fs::Metadata) -> bool {
    // SAFETY: geteuid has no inputs or preconditions.
    let uid = unsafe { libc::geteuid() };
    metadata.uid() == uid && metadata.permissions().mode() & 0o077 == 0
}

fn missing(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

fn open_private(path: &Path, write: bool) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .append(write)
        .create(write)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && private(&metadata),
        "activity files must be private"
    );
    Ok(file)
}

fn valid_id(id: &str) -> bool {
    (8..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn ensure_private_storage(path: &Path) -> Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    ensure_private_dir(path)
}

fn ensure_private_dir(path: &Path) -> Result<()> {
    let metadata = path.symlink_metadata()?;
    ensure!(
        metadata.is_dir() && private(&metadata),
        "activity storage must be private"
    );
    Ok(())
}

fn remove_private(path: &Path) -> Result<()> {
    match open_private(path, false) {
        Ok(_) => Ok(fs::remove_file(path)?),
        Err(error) if missing(&error) => Ok(()),
        Err(error) => Err(error),
    }
}

struct Segment {
    path: PathBuf,
    bucket: u64,
    index: u32,
    bytes: u64,
}

fn segments(dir: &Path) -> Result<Vec<Segment>> {
    let mut list = Vec::new();
    for item in fs::read_dir(dir)? {
        let item = item?;
        let name = item.file_name();
        let Some((bucket, index)) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".jsonl"))
            .and_then(|name| name.split_once('-'))
        else {
            continue;
        };
        let (Ok(bucket), Ok(index)) = (bucket.parse(), index.parse()) else {
            continue;
        };
        let metadata = item.path().symlink_metadata()?;
        ensure!(
            metadata.is_file() && private(&metadata),
            "activity segment must be private"
        );
        list.push(Segment {
            path: item.path(),
            bucket,
            index,
            bytes: metadata.len(),
        });
    }
    list.sort_unstable_by_key(|segment| (segment.bucket, segment.index));
    Ok(list)
}

fn expire(list: &mut Vec<Segment>, cutoff: u64) -> Result<()> {
    while list
        .first()
        .is_some_and(|item| item.bucket.saturating_add(SEGMENT_SECONDS) <= cutoff)
    {
        let expired = list.remove(0);
        fs::remove_file(expired.path)?;
    }
    Ok(())
}

fn trim(list: &mut Vec<Segment>, limit: u64) -> Result<()> {
    let mut occupied = list
        .iter()
        .fold(0u64, |total, segment| total.saturating_add(segment.bytes));
    let mut deleted = 0;
    for segment in list.iter() {
        if occupied <= limit {
            break;
        }
        fs::remove_file(&segment.path)?;
        occupied = occupied.saturating_sub(segment.bytes);
        deleted += 1;
    }
    list.drain(..deleted);
    Ok(())
}

fn append_receipt(dir: &Path, receipt: &Receipt, time: u64) -> Result<()> {
    let cutoff = time.saturating_sub(RECEIPT_AGE);
    if receipt.time < cutoff {
        return Ok(());
    }
    let mut bytes = serde_json::to_vec(receipt)?;
    ensure!(bytes.len() <= MAX_RECORD, "oversize push receipt");
    bytes.push(b'\n');
    let size = bytes.len() as u64;
    let mut list = segments(dir)?;
    expire(&mut list, cutoff)?;
    trim(&mut list, RECEIPT_BYTES - size)?;
    let bucket = receipt.time / SEGMENT_SECONDS * SEGMENT_SECONDS;
    let last = list.iter().rev().find(|item| item.bucket == bucket);
    let path = match last {
        Some(item) if item.bytes.saturating_add(size) <= MAX_SEGMENT => item.path.clone(),
        Some(item) => dir.join(format!("{bucket:020}-{:04}.jsonl", item.index + 1)),
        None => dir.join(format!("{bucket:020}-0000.jsonl")),
    };
    let mut file = open_private(&path, true)?;
    let offset = file.metadata()?.len();
    if let Err(error) = file.write_all(&bytes) {
        let _ = file.set_len(offset);
        return Err(error.into());
    }
    file.sync_data()?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn read_receipts(list: Vec<Segment>) -> Result<Vec<Receipt>> {
    let mut records = Vec::new();
    for item in list {
        let file = open_private(&item.path, false)?;
        ensure!(
            file.metadata()?.len() <= MAX_BYTES,
            "activity segment exceeds its size limit"
        );
        for line in BufReader::new(file).split(b'\n') {
            let line = line?;
            if !line.is_empty()
                && line.len() <= MAX_RECORD
                && let Ok(record) = serde_json::from_slice(&line)
            {
                records.push(record);
            }
        }
    }
    Ok(records)
}

fn existing_store() -> Result<Option<Store>> {
    let root = config::data_dir()?.join("activity");
    match root.symlink_metadata() {
        Ok(_) => Ok(Some(Store::at(root)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn read_recent(store: &Store, time: u64) -> Result<Recent> {
    let mut recent = store.load_recent()?;
    if recent.expire(time) && store.save_recent(&recent).is_err() {
        eprintln!("git peer could not remove expired peer activity");
    }
    Ok(recent)
}

pub fn recent() -> Result<Recent> {
    let Some(store) = existing_store()? else {
        return Ok(Recent::default());
    };
    let _lock = store.lock()?;
    read_recent(&store, now())
}

pub fn history() -> Result<History> {
    let Some(store) = existing_store()? else {
        return Ok(History::default());
    };
    read_history(&store)
}

fn read_history(store: &Store) -> Result<History> {
    let _lock = store.lock()?;
    if store.import_locked().is_err() {
        eprintln!("git peer could not archive some push receipts. Showing archived receipts.");
    }
    let time = now();
    let mut receipts = segments(&store.receipts)?;
    if expire(&mut receipts, time.saturating_sub(RECEIPT_AGE)).is_err() {
        eprintln!("git peer could not remove expired push receipts");
    }
    let mut retained_receipts = read_receipts(receipts)?;
    retained_receipts.sort_by_key(|receipt| receipt.time);
    let mut seen = HashSet::new();
    retained_receipts.retain(|receipt| {
        receipt.time >= time.saturating_sub(RECEIPT_AGE) && seen.insert(receipt.operation.clone())
    });
    let recent = read_recent(store, time)?;
    Ok(History {
        peers: recent.peers,
        receipts: retained_receipts,
        dropped: recent.dropped,
    })
}

pub fn store_receipt(receipt: &Receipt) -> Result<()> {
    let store = Store::open()?;
    ensure!(
        valid_id(&receipt.operation)
            && valid_id(&receipt.registration)
            && config::canonical_key(&receipt.peer).is_ok_and(|key| key == receipt.peer)
            && config::validate_name(&receipt.repository).is_ok(),
        "invalid activity receipt"
    );
    spool_receipt(&store, receipt)
}

fn spool_receipt(store: &Store, receipt: &Receipt) -> Result<()> {
    ensure_private_storage(&store.spool)?;
    let bytes = serde_json::to_vec(receipt)?;
    ensure!(bytes.len() <= MAX_RECORD, "oversize push receipt");
    // The receive hook publishes one bounded record without waiting for the
    // activity lock. The worker imports it and syncs persistent history.
    for seat in 0..SPOOL_SLOTS {
        let pending = store.spool.join(format!("{seat:02}.json"));
        if pending.try_exists()? {
            continue;
        }
        let staging = store.spool.join(format!("{seat:02}.tmp"));
        let mut file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&staging)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        };
        let mut published = false;
        let result = (|| -> Result<bool> {
            if pending.try_exists()? {
                return Ok(false);
            }
            file.write_all(&bytes)?;
            fs::rename(&staging, &pending)?;
            published = true;
            Ok(true)
        })();
        if !published {
            let _ = fs::remove_file(staging);
        }
        if result? {
            return Ok(());
        }
    }
    anyhow::bail!("push receipt storage is full")
}

pub fn clear() -> Result<()> {
    Store::open()?.clear_events()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_peer_counts_connections_and_invalidates_old_denials() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let store = Store::at(scratch.path().join("activity"))?;
        let peer = operation_id();
        let connection = |status| Handshake::new(peer.clone(), status);
        store.write_connections(vec![connection(ConnectionStatus::Denied)], 0, 0)?;
        let original = store.load_recent()?.peers.remove(0);
        store.write_connections(vec![connection(ConnectionStatus::Denied)], 0, 0)?;
        let current = store.load_recent()?.peers.remove(0);
        assert_eq!(current.id, original.id);
        assert_eq!(current.count, 2);

        store.write_connections(
            vec![
                connection(ConnectionStatus::Admitted),
                connection(ConnectionStatus::Denied),
            ],
            0,
            0,
        )?;
        let rows = store.load_recent()?.peers;
        assert_eq!(rows.len(), 1);
        assert_ne!(rows[0].id, original.id);
        assert_eq!(rows[0].status, ConnectionStatus::Denied);
        assert_eq!(rows[0].count, 4);
        Ok(())
    }

    #[test]
    fn recent_peer_limit_evicts_oldest_and_expiration_preserves_receipts() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let store = Store::at(scratch.path().join("activity"))?;
        let oldest = operation_id();
        let time = clock_ns();
        let batch = (0..=PEER_LIMIT)
            .map(|index| Handshake {
                peer: if index == 0 {
                    oldest.clone()
                } else {
                    operation_id()
                },
                status: ConnectionStatus::Unavailable,
                observed: time + index as u64,
            })
            .collect();
        store.write_connections(batch, 0, 0)?;
        let recent = store.load_recent()?;
        assert_eq!(recent.peers.len(), PEER_LIMIT);
        assert!(recent.peers.iter().all(|row| row.peer != oldest));
        assert!(
            recent
                .peers
                .windows(2)
                .all(|pair| pair[0].observed > pair[1].observed)
        );

        let receipt = accepted_receipt();
        spool_receipt(&store, &receipt)?;
        store.import_receipts()?;
        let simulated_time = time / 1_000_000_000 + EVENT_AGE + 1;
        assert!(read_recent(&store, simulated_time)?.peers.is_empty());
        assert!(store.load_recent()?.peers.is_empty());
        let mut segments = segments(&store.receipts)?;
        expire(&mut segments, simulated_time.saturating_sub(RECEIPT_AGE))?;
        let receipts: Vec<Receipt> = read_receipts(segments)?;
        assert_eq!(receipts[0].operation, receipt.operation);
        Ok(())
    }

    #[test]
    fn clear_rejects_connections_queued_before_it() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let store = Store::at(scratch.path().join("activity"))?;
        let first = Handshake::new(operation_id(), ConnectionStatus::Denied);
        store.write_connections(vec![], 3, first.observed)?;
        store.clear_events()?;
        let cleared = store.load_recent()?.cleared;
        let second = Handshake {
            peer: operation_id(),
            status: ConnectionStatus::Admitted,
            observed: cleared + 1,
        };
        let expected = second.peer.clone();
        let queued_at = first.observed;
        store.write_connections(vec![first, second], 3, queued_at)?;
        let recent = store.load_recent()?;
        assert_eq!(recent.dropped, 0);
        assert_eq!(recent.peers.len(), 1);
        assert_eq!(recent.peers[0].peer, expected);
        Ok(())
    }

    #[test]
    fn full_queue_drops_new_events_and_reports_the_count() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let store = Store::at(scratch.path().join("activity"))?;
        let (sender, receiver) = mpsc::sync_channel(QUEUE_LIMIT);
        let activity = Activity {
            sender,
            dropped: Arc::new(AtomicU64::new(0)),
            worker: Arc::new(Mutex::new(None)),
        };
        let reporter = activity.clone();
        let peer = operation_id();
        let (finished, completion) = mpsc::channel();
        let producer = std::thread::spawn(move || {
            for _ in 0..QUEUE_LIMIT + 3 {
                activity.connection(peer.clone(), ConnectionStatus::Denied);
            }
            let _ = finished.send(());
        });
        let result = completion.recv_timeout(Duration::from_secs(2));
        let queued = receiver.try_iter().count();
        drop(receiver);
        producer.join().unwrap();
        assert!(result.is_ok(), "reporting waited for space in the queue");
        assert_eq!(queued, QUEUE_LIMIT);
        let dropped = reporter.dropped.swap(0, Ordering::Relaxed);
        assert_eq!(dropped, 3);
        store.write_connections(Vec::new(), dropped, clock_ns())?;
        assert_eq!(store.load_recent()?.dropped, 3);
        Ok(())
    }

    fn accepted_receipt() -> Receipt {
        Receipt {
            operation: operation_id(),
            time: now(),
            repository: "fixture".into(),
            registration: "a".repeat(32),
            peer: operation_id(),
            mode: crate::push::PushMode::Direct,
            omitted_updates: 0,
            updates: Vec::new(),
        }
    }

    #[test]
    fn storage_rotates_oldest_receipt_segments() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let store = Store::at(scratch.path().join("activity"))?;
        let mut oldest = accepted_receipt();
        oldest.time -= SEGMENT_SECONDS;
        append_receipt(&store.receipts, &oldest, now())?;
        let old_segment = segments(&store.receipts)?.remove(0).path;
        open_private(&old_segment, true)?.set_len(RECEIPT_BYTES)?;

        let newest = accepted_receipt();
        append_receipt(&store.receipts, &newest, now())?;
        assert!(!old_segment.exists());
        let records = read_receipts(segments(&store.receipts)?)?;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].operation, newest.operation);
        Ok(())
    }

    #[test]
    fn history_reads_archived_receipts_when_import_has_errors() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let store = Store::at(scratch.path().join("activity"))?;
        let archived = accepted_receipt();
        spool_receipt(&store, &archived)?;
        store.import_receipts()?;

        let malformed = store.spool.join("00.json");
        open_private(&malformed, true)?.write_all(b"{\n")?;
        let pending = accepted_receipt();
        spool_receipt(&store, &pending)?;
        let expected = HashSet::from([archived.operation, pending.operation]);
        let operations = || -> Result<HashSet<String>> {
            Ok(read_history(&store)?
                .receipts
                .into_iter()
                .map(|receipt| receipt.operation)
                .collect())
        };
        assert_eq!(operations()?, expected);
        assert!(!malformed.exists());
        assert!(!store.spool.join("01.json").exists());

        let recoverable = accepted_receipt();
        spool_receipt(&store, &recoverable)?;
        let pending_path = store.spool.join("00.json");
        fs::set_permissions(&pending_path, fs::Permissions::from_mode(0o644))?;
        assert_eq!(operations()?, expected);
        assert!(pending_path.is_file());

        fs::set_permissions(&pending_path, fs::Permissions::from_mode(0o600))?;
        fs::set_permissions(&store.spool, fs::Permissions::from_mode(0o755))?;
        assert!(store.import_receipts().is_err());
        assert_eq!(operations()?, expected);
        assert!(pending_path.is_file());

        fs::set_permissions(&store.spool, fs::Permissions::from_mode(0o700))?;
        let mut expected = expected;
        expected.insert(recoverable.operation);
        assert_eq!(operations()?, expected);
        assert!(!pending_path.exists());
        Ok(())
    }

    #[test]
    fn full_receipt_spool_preserves_accepted_records_across_clear() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let store = Store::at(scratch.path().join("activity"))?;
        let previous = accepted_receipt();
        spool_receipt(&store, &previous)?;
        store.import_receipts()?;

        let mut operations = HashSet::new();
        for _ in 0..SPOOL_SLOTS {
            let receipt = accepted_receipt();
            operations.insert(receipt.operation.clone());
            spool_receipt(&store, &receipt)?;
        }
        let rejected = accepted_receipt();
        let error = spool_receipt(&store, &rejected).unwrap_err();
        assert_eq!(error.to_string(), "push receipt storage is full");

        DirBuilder::new().mode(0o700).create(&store.events)?;
        let event = store.events.join(format!("{:020}-0000.jsonl", now()));
        open_private(&event, true)?.write_all(b"legacy event\n")?;
        fs::set_permissions(&event, fs::Permissions::from_mode(0o644))?;
        assert!(store.clear_events().is_err());
        assert!(event.is_file());

        fs::set_permissions(&event, fs::Permissions::from_mode(0o600))?;
        store.clear_events()?;
        assert!(segments(&store.events)?.is_empty());
        assert_eq!(fs::read_dir(&store.spool)?.count(), SPOOL_SLOTS);
        store.import_receipts()?;
        assert_eq!(fs::read_dir(&store.spool)?.count(), 0);

        operations.insert(previous.operation);
        let saved: Vec<Receipt> = read_receipts(segments(&store.receipts)?)?;
        let saved: HashSet<_> = saved.into_iter().map(|receipt| receipt.operation).collect();
        assert_eq!(saved, operations);
        assert!(!saved.contains(&rejected.operation));
        Ok(())
    }

    #[test]
    fn receipt_spools_without_waiting_for_the_history_lock() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let store = Store::at(scratch.path().join("activity"))?;
        let receipt = accepted_receipt();
        let operation = receipt.operation.clone();
        let lock = store.lock()?;
        let (finished, completion) = mpsc::channel();
        let spool_path = store.root.clone();
        let hook = std::thread::spawn(move || {
            let result = Store::at(spool_path).and_then(|store| spool_receipt(&store, &receipt));
            let _ = finished.send(result);
        });
        let result = completion.recv_timeout(Duration::from_secs(2));
        let waiting_for_import = segments(&store.receipts)?.is_empty();
        drop(lock);
        hook.join().unwrap();
        assert!(waiting_for_import);
        result.map_err(|_| anyhow::anyhow!("hook waited for the history lock"))??;
        store.import_receipts()?;
        let saved: Vec<Receipt> = read_receipts(segments(&store.receipts)?)?;
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].operation, operation);
        assert!(!store.spool.join("00.json").exists());
        Ok(())
    }
}
