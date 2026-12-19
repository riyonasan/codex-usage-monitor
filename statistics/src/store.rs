use super::{ingest::*, Fault, Result};
use rusqlite::{params, Connection, Transaction};
use std::{fs, io::Write, path::Path, time::Duration};

pub(crate) struct Store {
    // One writer across both normal and font-comparison instances. SQLite
    // readers can still open the database during collection.
    _writer: fs::File,
    pub db: Connection,
    pub keys: Keys,
    pub excluded: Vec<(i64, i64)>,
}

fn load_key(dir: &Path, existing: bool) -> Result<Keys> {
    let file = dir.join("stats.key");
    let mut key = [0; 32];
    match fs::read(&file) {
        Ok(bytes) => key = bytes.try_into().map_err(|_| Fault::Key)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !existing => {
            getrandom::fill(&mut key).map_err(|_| Fault::Key)?;
            let mut output = fs::File::create_new(&file).map_err(|_| Fault::Key)?;
            output
                .write_all(&key)
                .and_then(|_| output.sync_all())
                .map_err(|_| Fault::Key)?;
        }
        _ => return Err(Fault::Key),
    }
    Ok(Keys::new(key))
}

impl Store {
    pub fn open(dir: &Path, app: &str) -> Result<Self> {
        fs::create_dir_all(dir).map_err(|_| Fault::Storage)?;
        let writer = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("stats.writer"))
            .map_err(|_| Fault::Storage)?;
        writer.try_lock().map_err(|_| Fault::Busy)?;
        let path = dir.join("stats.sqlite3");
        let existing = path.exists();
        let mut db = Connection::open(path)?;
        db.busy_timeout(Duration::from_millis(100))?;
        let version: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version > 1 {
            return Err(Fault::NewerVersion);
        }
        let keys = load_key(dir, existing && version != 0)?;
        db.execute_batch(
            "PRAGMA trusted_schema=OFF; PRAGMA secure_delete=ON; PRAGMA cache_size=-2048;",
        )?;
        if version == 0 {
            let tx = db.transaction()?;
            tx.execute_batch(include_str!("schema.sql"))?;
            tx.execute(
                "INSERT INTO metadata VALUES(1,?1,?2,?3)",
                params![keys.id("device", b"local"), std::env::consts::OS, app],
            )?;
            tx.commit()?;
        } else {
            let device: Id =
                db.query_row("SELECT device FROM metadata WHERE id=1", [], |r| r.get(0))?;
            if device != keys.id("device", b"local") {
                return Err(Fault::Key);
            }
        }
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
        let excluded = db
            .prepare("SELECT start_ms,end_ms FROM exclusions")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Self {
            _writer: writer,
            db,
            keys,
            excluded,
        })
    }

    pub fn erase(&mut self, from: i64, through: i64) -> Result<()> {
        if from > through {
            return Err(Fault::Storage);
        }
        let tx = self.db.transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO exclusions VALUES(?1,?2)",
            [from, through],
        )?;
        let mut reviews = Vec::new();
        {
            let mut rows=tx.prepare("SELECT account,response,role='Guardian' FROM usage_events WHERE at_ms BETWEEN ?1 AND ?2")?;
            for row in rows.query_map([from, through], |r| {
                Ok((r.get::<_, Id>(0)?, r.get::<_, Id>(1)?, r.get::<_, bool>(2)?))
            })? {
                let (account, id, review) = row?;
                suppress(&tx, &self.keys, account, id, review)?;
                if review {
                    reviews.push((account, id));
                }
            }
        }
        for (account, id) in reviews {
            remove_unscoped_copy(&tx, account, id)?;
        }
        for table in [
            "usage_events",
            "sessions",
            "contexts",
            "legacy_usage",
            "modern_threads",
            "quota_observations",
        ] {
            tx.execute(
                &format!("DELETE FROM {table} WHERE at_ms BETWEEN ?1 AND ?2"),
                [from, through],
            )?;
        }
        tx.execute("DELETE FROM timings WHERE at_ms BETWEEN ?1 AND ?2 OR (coalesce(start_ms,at_ms)<=?2 AND coalesce(end_ms,at_ms)>=?1)",[from,through])?;
        tx.execute(
            "DELETE FROM gaps WHERE end_ms>=?1 AND start_ms<=?2",
            [from, through],
        )?;
        // A checkpoint may contain a pending response or settings from the
        // removed period. Rebuild cursors, applying exclusions on every replay.
        tx.execute_batch("DELETE FROM ingestion_state; DELETE FROM intervals;")?;
        tx.commit()?;
        self.excluded.push((from, through));
        self.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        Ok(())
    }
}

pub(crate) fn blocked(excluded: &[(i64, i64)], from: i64, to: i64) -> bool {
    excluded.iter().any(|&(a, b)| a <= to && from <= b)
}

pub(crate) fn gap(
    tx: &Transaction<'_>,
    from: i64,
    to: i64,
    account: Id,
    reason: &str,
    count: u64,
) -> Result<()> {
    tx.prepare_cached(
        "INSERT INTO gaps VALUES(?1,?2,?3,?4,?5)
        ON CONFLICT DO UPDATE SET count=max(count,excluded.count)",
    )?
    .execute(params![
        from,
        to,
        account,
        reason,
        i64::try_from(count).map_err(|_| Fault::Storage)?
    ])?;
    Ok(())
}

pub(crate) fn quota(tx: &Transaction<'_>, q: &Quota, source: &str) -> Result<()> {
    // The server's hidden precision is unknown. Use a conservative one-point
    // quantum even when individual readings include decimal places.
    tx.prepare_cached("INSERT INTO quota_observations(account,minutes,at_ms,source,plan,used,reset_ms,step)
        VALUES(?1,?2,?3,?4,?5,?6,?7,1)
        ON CONFLICT DO UPDATE SET conflict=1
        WHERE used!=excluded.used OR reset_ms IS NOT excluded.reset_ms OR plan IS NOT excluded.plan")?
        .execute(params![q.account,q.minutes,q.at,source,q.plan,q.used,q.reset])?;
    Ok(())
}

fn response(tx: &Transaction<'_>, r: &Response) -> Result<()> {
    let t = r.tokens;
    let c = &r.conditions;
    let inserted = tx
        .prepare_cached(
            "INSERT INTO usage_events(
        account,response,at_ms,thread,turn,input,cached,cache_write,output,reasoning,total,
        cumulative,continuity,role,auth,charge,rule,model,effort,tier,persistent,runtime_cli,
        model_source,effort_source,tier_source,mode_source,cli_source,forwarded)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,
        ?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28) ON CONFLICT DO NOTHING",
        )?
        .execute(params![
            r.account,
            r.id,
            r.at,
            r.thread,
            r.turn,
            t.input,
            t.cached,
            t.write,
            t.output,
            t.reasoning,
            t.total,
            r.cumulative,
            format!("{:?}", r.continuity),
            format!("{:?}", r.role),
            format!("{:?}", r.auth),
            format!("{:?}", r.charge()),
            FORMAT,
            c.model.value,
            c.effort.value,
            c.tier.value,
            c.persistent,
            c.runtime_version.value,
            format!("{:?}", c.model.source),
            format!("{:?}", c.effort.source),
            format!("{:?}", c.tier.source),
            format!("{:?}", c.mode_source),
            format!("{:?}", c.runtime_version.source),
            r.forwarded
        ])?;
    if inserted != 0 {
        return Ok(());
    }
    let (old,at,auth,role,forwarded,conflict):(Tokens,i64,String,String,bool,bool)=tx.prepare_cached(
        "SELECT input,cached,cache_write,output,reasoning,total,at_ms,auth,role,forwarded,conflict FROM usage_events WHERE account=?1 AND response=?2")?
        .query_row(params![r.account,r.id],|row|Ok((Tokens{input:row.get(0)?,cached:row.get(1)?,write:row.get(2)?,
            output:row.get(3)?,reasoning:row.get(4)?,total:row.get(5)?},row.get(6)?,row.get(7)?,row.get(8)?,row.get(9)?,row.get(10)?)))?;
    if reconcile(&old, &t) == Match::Conflict
        || (auth != "Unknown" && r.auth != Auth::Unknown && auth != format!("{:?}", r.auth))
        || (role == "Guardian") != (r.role == Role::Guardian)
    {
        tx.execute(
            "UPDATE usage_events SET conflict=1 WHERE account=?1 AND response=?2",
            params![r.account, r.id],
        )?;
        gap(tx, at.min(r.at), at.max(r.at), r.account, "Conflict", 1)?;
    } else if forwarded && !r.forwarded && !conflict {
        // The child's own response carries its actual sampling conditions
        // and timestamp. The parent's delayed echo may have arrived first.
        let mut primary = r.clone();
        if primary.auth == Auth::Unknown {
            primary.auth = match auth.as_str() {
                "ChatGpt" => Auth::ChatGpt,
                "ApiKey" => Auth::ApiKey,
                _ => Auth::Unknown,
            };
        }
        tx.execute(
            "DELETE FROM usage_events WHERE account=?1 AND response=?2",
            params![r.account, r.id],
        )?;
        response(tx, &primary)?;
    } else if auth == "Unknown" && r.auth != Auth::Unknown {
        tx.execute(
            "UPDATE usage_events SET auth=?3, charge=?4 WHERE account=?1 AND response=?2",
            params![
                r.account,
                r.id,
                format!("{:?}", r.auth),
                format!("{:?}", r.charge())
            ],
        )?;
    }
    Ok(())
}

pub(crate) fn event_time(event: &Event) -> Option<Millis> {
    match event {
        Event::Session(at, _)
        | Event::Context { at, .. }
        | Event::Modern { at, .. }
        | Event::Timing { at, .. }
        | Event::PlanEcho { at, .. }
        | Event::Legacy { at, .. } => Some(*at),
        Event::Response(r) => Some(r.at),
        Event::Quota(q) => Some(q.at),
        Event::Problem(at, ..) => *at,
    }
}

fn suppression(keys: &Keys, account: Id, id: Id) -> Id {
    let mut input = [0; 32];
    input[..16].copy_from_slice(&account);
    input[16..].copy_from_slice(&id);
    keys.id("suppressed-response", &input)
}

fn suppress(tx: &Transaction<'_>, keys: &Keys, account: Id, id: Id, review: bool) -> Result<()> {
    let mut hide = tx.prepare_cached("INSERT OR IGNORE INTO suppressed VALUES(?1)")?;
    hide.execute([suppression(keys, account, id)])?;
    if review {
        let domain = if account == UNKNOWN_ACCOUNT {
            "suppressed-unscoped-review"
        } else {
            "suppressed-review"
        };
        hide.execute([keys.id(domain, &id)])?;
    }
    Ok(())
}

// A scoped child and an unscoped parent can report the same review or vice versa.
// Two distinct known accounts never suppress each other's responses.
fn remove_unscoped_copy(tx: &Transaction<'_>, account: Id, id: Id) -> Result<()> {
    tx.prepare_cached("DELETE FROM usage_events WHERE response=?1 AND role='Guardian' AND (account=zeroblob(16) OR ?2=zeroblob(16))")?
        .execute(params![id,account])?;
    Ok(())
}

pub(crate) fn persist(
    tx: &Transaction<'_>,
    keys: &Keys,
    event: &Event,
    excluded: &[(i64, i64)],
    since: i64,
) -> Result<()> {
    let Some(at) = event_time(event) else {
        return Ok(());
    };
    let erased = blocked(excluded, at, at);
    if !excluded.is_empty() {
        if let Event::Response(r) = event {
            let review = r.role == Role::Guardian;
            if erased {
                suppress(tx, keys, r.account, r.id, review)?;
                tx.prepare_cached("DELETE FROM usage_events WHERE account=?1 AND response=?2")?
                    .execute(params![r.account, r.id])?;
                if review {
                    remove_unscoped_copy(tx, r.account, r.id)?;
                }
            } else {
                let token = suppression(keys, r.account, r.id);
                let alias = if !review {
                    token
                } else if r.account == UNKNOWN_ACCOUNT {
                    keys.id("suppressed-review", &r.id)
                } else {
                    keys.id("suppressed-unscoped-review", &r.id)
                };
                if tx
                    .prepare_cached(
                        "SELECT EXISTS(SELECT 1 FROM suppressed WHERE token IN (?1,?2))",
                    )?
                    .query_row([token, alias], |r| r.get::<_, bool>(0))?
                {
                    return Ok(());
                }
            }
        }
    }
    if at < since || erased {
        return Ok(());
    }
    match event {
        Event::Session(_, s) => {
            tx.prepare_cached(
                "INSERT OR IGNORE INTO sessions VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
            )?
            .execute(params![
                s.thread,
                at,
                s.account,
                s.scoped,
                s.root,
                s.parent,
                s.fork,
                s.history_base,
                format!("{:?}", s.role),
                s.source,
                s.originator,
                s.cli,
                format!("{:?}", s.auth)
            ])?;
        }
        Event::Context {
            thread,
            turn,
            conditions,
            ..
        } => {
            tx.prepare_cached("INSERT OR IGNORE INTO contexts VALUES(?1,?2,?3,?4)")?
                .execute(params![
                    thread,
                    turn,
                    at,
                    serde_json::to_string(conditions).map_err(|_| Fault::Storage)?
                ])?;
        }
        Event::Modern { thread, .. } => {
            tx.prepare_cached("INSERT OR IGNORE INTO modern_threads VALUES(?1,?2)")?
                .execute(params![thread, at])?;
        }
        Event::Response(r) => response(tx, r)?,
        Event::PlanEcho { account, id, .. } => {
            tx.prepare_cached("UPDATE usage_events SET plan_echo=1 WHERE account=?1 AND response=?2 AND at_ms=?3 AND plan_echo=0")?
                .execute(params![account,id,at])?;
        }
        Event::Quota(q) => quota(tx, q, "log")?,
        Event::Legacy { thread, tokens, .. } => {
            tx.prepare_cached("INSERT OR IGNORE INTO legacy_usage VALUES(?1,?2,?3,?4)")?
                .execute(params![thread, at, tokens.output, tokens.input])?;
        }
        Event::Timing {
            thread,
            turn,
            id,
            kind,
            start,
            end,
            duration,
            ttft,
            ..
        } => {
            if blocked(excluded, start.unwrap_or(at), end.unwrap_or(at)) {
                return Ok(());
            }
            let quality = match (start, end) {
                (Some(a), Some(b)) if b > a => "complete",
                (Some(a), Some(b)) if a == b => "zero",
                (Some(_), Some(_)) => "reversed",
                _ => "missing",
            };
            tx.prepare_cached(
                "INSERT OR IGNORE INTO timings VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            )?
            .execute(params![
                thread, turn, id, at, kind, start, end, duration, ttft, quality
            ])?;
        }
        Event::Problem(_, account, issue) => {
            if *issue != Issue::InheritedCopy && *issue != Issue::InvalidWindow {
                gap(tx, at, at, *account, &format!("{issue:?}"), 1)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn unchanged(
    db: &Connection,
    id: Id,
    size: i64,
    modified: i64,
    since: i64,
) -> Result<Option<bool>> {
    use rusqlite::OptionalExtension;
    Ok(db
        .prepare_cached(
            "SELECT status='undated' FROM ingestion_state WHERE file_id=?1 AND file_size=?2
        AND modified=?3 AND since_ms<=?4 AND format=?5 AND status IN ('complete','undated')",
        )?
        .query_row(params![id, size, modified, since, FORMAT], |r| r.get(0))
        .optional()?)
}

pub(crate) fn invalidate(tx: &Transaction<'_>) -> Result<()> {
    tx.prepare_cached("DELETE FROM intervals")?.execute([])?;
    Ok(())
}
