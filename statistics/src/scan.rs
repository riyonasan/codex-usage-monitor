//! Discover changed files only. Decode outside a transaction, commit one
//! bounded batch together with its cursor, then check the live queue again.
use super::{
    ingest::*,
    millis, now,
    store::{self, Store},
    Fault, Result,
};
use rusqlite::{params, OptionalExtension};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{BufRead, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

struct Source {
    path: PathBuf,
    id: Id,
    compressed: bool,
    size: i64,
    modified: i64,
}

pub(crate) struct Scan {
    files: Vec<Source>,
    cursor: Option<Cursor>,
    pub done: usize,
    pub total: usize,
    pub failed: usize,
    pub bytes: u64,
    pub changed: bool,
    since: i64,
}

struct Cursor {
    source: Source,
    generation: i64,
    state: Checkpoint,
    input: Box<dyn BufRead>,
    original: Option<File>,
    guard: Id,
    buffer: Vec<u8>,
    retain_checkpoint: bool,
}

// One covering-index read per scan, instead of a separate SQLite read
// transaction and checkpoint blob lookup for each file on every live poll.
type Signatures = HashMap<Id, (i64, i64, bool)>;

fn signatures(store: &Store, since: i64) -> Result<Signatures> {
    let mut stmt = store.db.prepare_cached(
        "SELECT file_id,file_size,modified,status='undated'
         FROM ingestion_state WHERE modified>=?1 AND since_ms<=?2 AND format=?3
         AND status IN ('complete','undated')",
    )?;
    let rows = stmt.query_map(
        params![since.saturating_mul(1_000_000), since, FORMAT],
        |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))),
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn discover(
    dir: &Path,
    root: &Path,
    store: &Store,
    known: &Signatures,
    scan: &mut Scan,
    depth: usize,
) {
    if depth > 12 {
        scan.failed += 1;
        return;
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if depth == 0 && e.kind() == std::io::ErrorKind::NotFound => return,
        Err(_) => {
            scan.failed += 1;
            return;
        }
    };
    for item in entries {
        let Ok(entry) = item else {
            scan.failed += 1;
            continue;
        };
        let Ok(meta) = entry.metadata() else {
            scan.failed += 1;
            continue;
        };
        if meta.is_symlink() {
            continue;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if meta.file_attributes() & 0x400 != 0 {
                continue;
            }
        }
        let path = entry.path();
        if meta.is_dir() {
            discover(&path, root, store, known, scan, depth + 1);
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let compressed = name.ends_with(".jsonl.zst");
        if !meta.is_file() || !(compressed || name.ends_with(".jsonl")) {
            continue;
        }
        let Ok(time) = meta.modified() else {
            scan.failed += 1;
            continue;
        };
        if millis(time) < scan.since {
            continue;
        }
        let modified = time
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            .min(i64::MAX as u128) as i64;
        let size = meta.len() as i64;
        let id = store.keys.id(
            "file",
            path.strip_prefix(root)
                .unwrap_or(&path)
                .as_os_str()
                .as_encoded_bytes(),
        );
        if let Some(&(bytes, time, undated_error)) = known.get(&id) {
            if size == bytes && modified == time {
                scan.failed += usize::from(undated_error);
                continue;
            }
        }
        scan.files.push(Source {
            path,
            id,
            compressed,
            size,
            modified,
        });
    }
}

// Check both the header and the last committed bytes on append. No original
// log bytes or portable content hashes are written to SQLite.
fn fingerprint(keys: &Keys, file: &mut File, end: u64) -> std::io::Result<Id> {
    let n = end.min(2048) as usize;
    let mut bytes = [0u8; 4096];
    file.rewind()?;
    file.read_exact(&mut bytes[..n])?;
    file.seek(SeekFrom::Start(end - n as u64))?;
    file.read_exact(&mut bytes[2048..2048 + n])?;
    Ok(keys.id("prefix", &bytes))
}

impl Cursor {
    fn open(store: &Store, mut source: Source, since: i64) -> Result<Self> {
        let existing = store
            .db
            .prepare_cached(
                "SELECT generation,file_size,modified,guard,checkpoint,format,since_ms,status
             FROM ingestion_state WHERE file_id=?1",
            )?
            .query_row([source.id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, Id>(3)?,
                    row.get::<_, Option<Vec<u8>>>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, String>(7)?,
                ))
            })
            .optional()?;
        let mut file = File::open(&source.path).map_err(|_| Fault::Source)?;
        let metadata = file.metadata().map_err(|_| Fault::Source)?;
        source.size = metadata.len() as i64;
        source.modified = metadata
            .modified()
            .map_err(|_| Fault::Source)?
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            .min(i64::MAX as u128) as i64;
        let mut state = Checkpoint::default();
        let mut generation = 1;
        let mut guard = [0; 16];
        if let Some((old_gen, size, modified, saved, blob, format, from, status)) = existing {
            generation = old_gen + 1;
            let exact = source.modified == modified && source.size == size;
            let append = !source.compressed && source.size > size;
            if format == FORMAT && from <= since && status != "failed" && (exact || append) {
                if let Some(cp) =
                    blob.and_then(|bytes| serde_json::from_slice::<Checkpoint>(&bytes).ok())
                {
                    if source.compressed
                        || (cp.offset <= source.size as u64
                            && fingerprint(&store.keys, &mut file, cp.offset).ok() == Some(saved))
                    {
                        state = cp;
                        guard = saved;
                        generation = old_gen;
                    }
                }
            }
        }
        file.seek(SeekFrom::Start(if source.compressed {
            0
        } else {
            state.offset
        }))
        .map_err(|_| Fault::Source)?;
        let original = if source.compressed {
            None
        } else {
            Some(file.try_clone().map_err(|_| Fault::Source)?)
        };
        let mut input = stream(file, source.compressed).map_err(|_| Fault::Source)?;
        if source.compressed && state.offset > 0 {
            let n = std::io::copy(&mut input.by_ref().take(state.offset), &mut std::io::sink())
                .map_err(|_| Fault::Source)?;
            if n != state.offset {
                return Err(Fault::Source);
            }
        }
        Ok(Self {
            source,
            generation,
            state,
            input,
            original,
            guard,
            buffer: Vec::new(),
            retain_checkpoint: true,
        })
    }

    fn batch(&mut self, store: &mut Store, scan: &mut Scan) -> Result<bool> {
        let mut events = Vec::with_capacity(128);
        let before = self.state.offset;
        let mut done = false;
        for _ in 0..1024 {
            let Some(row) =
                read_row(&mut self.input, &mut self.buffer).map_err(|_| Fault::Source)?
            else {
                done = true;
                break;
            };
            self.state.accept(&store.keys, row, &mut |event| {
                if let Some(at) = store::event_time(&event) {
                    // A later row could still carry cumulative usage or a
                    // pending response from an earlier, erased record.
                    self.retain_checkpoint &=
                        at >= scan.since && !store::blocked(&store.excluded, at, at);
                }
                events.push(event);
            });
            if self.state.offset - before >= 4 * 1024 * 1024 {
                break;
            }
        }
        scan.bytes += self.state.offset - before;
        if let Some(file) = &mut self.original {
            // Cloned handles refer to the same file generation and share the
            // OS offset. Restore the buffered reader's physical position.
            let physical = file.stream_position().map_err(|_| Fault::Source)?;
            self.guard =
                fingerprint(&store.keys, file, self.state.offset).map_err(|_| Fault::Source)?;
            file.seek(SeekFrom::Start(physical))
                .map_err(|_| Fault::Source)?;
        }
        let checkpoint = serde_json::to_vec(&self.state).map_err(|_| Fault::Storage)?;
        let tx = store.db.transaction()?;
        let changes = tx.total_changes();
        for e in &events {
            store::persist(&tx, &store.keys, e, &store.excluded, scan.since)?;
        }
        if done && self.state.undated_error {
            // An undated malformed line cannot be assigned to a particular turn.
            // Keep the count on the source, never record the line or its error.
            scan.failed += 1;
        }
        if tx.total_changes() != changes {
            store::invalidate(&tx)?;
            scan.changed = true;
        }
        let s = &self.source;
        tx.prepare_cached("INSERT OR REPLACE INTO ingestion_state VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)")?
            .execute(params![s.id,self.generation,s.compressed,s.size,s.modified,self.guard,i64::try_from(self.state.offset).map_err(|_|Fault::Storage)?,
                self.retain_checkpoint.then_some(checkpoint),FORMAT,scan.since,now(),i64::try_from(self.state.errors).map_err(|_|Fault::Storage)?,if !done{"partial"}else if self.state.undated_error{"undated"}else{"complete"}])?;
        #[cfg(test)]
        if std::env::var_os("STATS_CRASH_TEST").is_some_and(|p| self.source.path.starts_with(p)) {
            std::process::exit(91);
        }
        tx.commit()?;
        Ok(done)
    }
}

impl Scan {
    pub fn start(root: &Path, store: &Store, since: i64) -> Result<Self> {
        let known = signatures(store, since)?;
        let mut scan = Self {
            files: Vec::new(),
            cursor: None,
            done: 0,
            total: 0,
            failed: 0,
            bytes: 0,
            changed: false,
            since,
        };
        for dir in ["sessions", "archived_sessions"] {
            discover(&root.join(dir), root, store, &known, &mut scan, 0);
        }
        scan.files.sort_by_key(|s| s.modified);
        scan.total = scan.files.len();
        Ok(scan)
    }

    pub fn step(&mut self, store: &mut Store) -> Result<bool> {
        if self.cursor.is_none() {
            let Some(file) = self.files.pop() else {
                return Ok(true);
            };
            let id = file.id;
            match Cursor::open(store, file, self.since) {
                Ok(cursor) => self.cursor = Some(cursor),
                Err(Fault::Source) => {
                    self.fail(store, id)?;
                    return Ok(false);
                }
                Err(e) => return Err(e),
            }
        }
        let Some(mut cursor) = self.cursor.take() else {
            return Ok(true);
        };
        match cursor.batch(store, self) {
            Ok(true) => self.done += 1,
            Ok(false) => self.cursor = Some(cursor),
            Err(Fault::Source) => self.fail(store, cursor.source.id)?,
            Err(e) => return Err(e),
        }
        Ok(self.cursor.is_none() && self.files.is_empty())
    }

    fn fail(&mut self, store: &mut Store, id: Id) -> Result<()> {
        self.failed += 1;
        self.done += 1;
        store.db.execute(
            "INSERT INTO ingestion_state VALUES(?1,0,0,0,0,zeroblob(16),0,NULL,?2,?3,?4,1,'failed')
            ON CONFLICT(file_id) DO UPDATE SET status='failed',errors=errors+1",
            params![id, FORMAT, self.since, now()],
        )?;
        Ok(())
    }
}
