//! Enrich current spectral-library candidates by exact full InChIKey.

#[cfg(test)]
#[path = "chemical_tests.rs"]
mod tests;
#[path = "chemical_index.rs"]
mod index;

pub use index::{QLEVER, Snapshot, copy_snapshot};
use index::refresh_at;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use chemical_identity::{Answer, Chemical, InChIKey, Lookup, MalformedCid, PubchemCid, Qid};
use indicatif::{ProgressBar, ProgressStyle};
use reqwest::blocking::Client;
use reqwest::header::{ACCEPT, RETRY_AFTER};
use rusqlite::{Connection, OpenFlags, params};
use serde_json::Value;

/// The decision for each looked-up key, or the malformed PubChem CID that refuses it.
type Answers = BTreeMap<InChIKey, Result<Answer, MalformedCid>>;

#[derive(Debug)]
struct RateLimited(Duration);

impl std::fmt::Display for RateLimited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Wikidata Query Service rate limited (Retry-After: {} seconds)",
            self.0.as_secs()
        )
    }
}

impl std::error::Error for RateLimited {}

const WDQS: &str = "https://query.wikidata.org/sparql";
const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS chemical_lookups (
    inchikey TEXT PRIMARY KEY,
    status TEXT NOT NULL CHECK (status IN ('matched','not_found','ambiguous')),
    checked_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);
CREATE TABLE IF NOT EXISTS chemical_entities (
    inchikey TEXT NOT NULL REFERENCES chemical_lookups(inchikey) ON DELETE CASCADE,
    wikidata_qid TEXT NOT NULL,
    name TEXT,
    PRIMARY KEY(inchikey,wikidata_qid)
);
CREATE TABLE IF NOT EXISTS chemical_pubchem_ids (
    inchikey TEXT NOT NULL,
    wikidata_qid TEXT NOT NULL,
    pubchem_cid TEXT NOT NULL,
    PRIMARY KEY(inchikey,wikidata_qid,pubchem_cid),
    FOREIGN KEY(inchikey,wikidata_qid)
        REFERENCES chemical_entities(inchikey,wikidata_qid) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS chemical_index_lookup_versions (
    inchikey TEXT PRIMARY KEY,
    generation INTEGER NOT NULL
);
"#;

/// A structure identified by its full InChIKey, not its short connectivity key.
pub trait ChemicalStructure {
    fn full_inchikey(&self) -> &str;
}

impl ChemicalStructure for str {
    fn full_inchikey(&self) -> &str {
        self
    }
}

impl ChemicalStructure for String {
    fn full_inchikey(&self) -> &str {
        self
    }
}

/// A Wikidata item whose exact P235 statement identifies a chemical structure.
/// Neither the item nor a spectral-library hit proves presence in a sample.
pub trait ChemicalEntity: ChemicalStructure {
    fn wikidata_qid(&self) -> Qid;
    fn name(&self) -> Option<&str>;
    fn pubchem_cids(&self) -> &BTreeSet<PubchemCid>;
}

impl ChemicalStructure for Chemical {
    fn full_inchikey(&self) -> &str {
        self.inchikey.as_str()
    }
}

impl ChemicalEntity for Chemical {
    fn wikidata_qid(&self) -> Qid {
        self.qid
    }

    fn name(&self) -> Option<&str> {
        self.label.as_deref()
    }

    fn pubchem_cids(&self) -> &BTreeSet<PubchemCid> {
        &self.pubchem_cids
    }
}

/// One enrichment run; `limit` caps new lookups, not the number of source hits.
pub struct EnrichOptions {
    pub database: PathBuf,
    /// Optional shared SQLite snapshot; read-only and never copied into this job.
    pub index: Option<PathBuf>,
    pub batch_size: usize,
    pub limit: Option<usize>,
    pub refresh: bool,
    pub verbose: bool,
}

/// Counts for distinct full InChIKeys, rather than spectral hit rows.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub distinct_keys: usize,
    pub reused: usize,
    pub pending: usize,
    pub attempted: usize,
    pub matched: usize,
    pub not_found: usize,
    pub ambiguous: usize,
    /// Distinct library keys that are not full InChIKeys, never looked up.
    pub not_full_keys: usize,
    /// Keys left without an answer because an item states a malformed PubChem CID.
    pub refused: usize,
}

/// Resolve current full InChIKeys against a complete local snapshot, if present,
/// otherwise bounded WDQS queries. Recheck cached keys when the index changes.
pub fn enrich(options: &EnrichOptions) -> Result<Summary> {
    enrich_at(options, WDQS)
}

/// Replace a standalone local QLever P235 snapshot; incomplete downloads retain the old index.
pub fn refresh_snapshot(database: &Path, endpoint: &str) -> Result<Snapshot> {
    refresh_at(database, endpoint)
}

fn require_annotations(db: &Connection) -> Result<()> {
    let present: i64 = db.query_row(
        "SELECT count(*) FROM sqlite_master WHERE
         (name='annotation_hits' AND type='table') OR
         (name='annotation_current_runs' AND type='view')",
        [],
        |row| row.get(0),
    )?;
    ensure!(
        present == 2,
        "annotation hits and current-run view are required; run hocofaisan first"
    );
    Ok(())
}

fn pending_keys(
    db: &Connection,
    options: &EnrichOptions,
    summary: &mut Summary,
    generation: Option<i64>,
) -> Result<Vec<InChIKey>> {
    let sql = if generation.is_some() {
        "SELECT k.inchikey, l.status, v.generation FROM (
             SELECT DISTINCT h.library_inchikey AS inchikey
             FROM annotation_current_runs AS r JOIN annotation_hits AS h ON h.run_id = r.id
             WHERE r.status = 'hits' AND h.library_inchikey IS NOT NULL
               AND trim(h.library_inchikey) <> ''
         ) k LEFT JOIN chemical_lookups l ON l.inchikey=k.inchikey
         LEFT JOIN chemical_index_lookup_versions v ON v.inchikey=k.inchikey ORDER BY k.inchikey"
    } else {
        "SELECT k.inchikey, l.status, NULL FROM (
             SELECT DISTINCT h.library_inchikey AS inchikey
             FROM annotation_current_runs AS r JOIN annotation_hits AS h ON h.run_id = r.id
             WHERE r.status = 'hits' AND h.library_inchikey IS NOT NULL
               AND trim(h.library_inchikey) <> ''
         ) k LEFT JOIN chemical_lookups l ON l.inchikey=k.inchikey ORDER BY k.inchikey"
    };
    let mut query = db.prepare(sql)?;
    let mut rows = query.query([])?;
    let mut pending = Vec::new();
    while let Some(row) = rows.next()? {
        let Ok(key) = row.get_ref(0)?.as_str()?.parse::<InChIKey>() else {
            summary.not_full_keys += 1;
            continue;
        };
        summary.distinct_keys += 1;
        let status: Option<&str> = row.get_ref(1)?.as_str().ok();
        let lookup_generation: Option<i64> = row.get(2)?;
        if !options.refresh && status.is_some()
            && generation.is_none_or(|current| lookup_generation == Some(current)) {
            summary.reused += 1;
            continue;
        }
        summary.pending += 1;
        if pending.len() < options.limit.unwrap_or(usize::MAX) {
            pending.push(key);
        }
    }
    Ok(pending)
}

fn lookup_batch(client: &Client, endpoint: &str, keys: &[InChIKey]) -> Result<Answers> {
    let lookup = Lookup::new(keys);
    let response = client
        .get(endpoint)
        .header(ACCEPT, "application/sparql-results+json")
        .query(&[("query", lookup.query()), ("format", "json")])
        .send()
        .context("Wikidata Query Service request")?;
    if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("not supplied");
        let seconds = retry_after.parse::<u64>().ok().filter(|&value| value <= 1800)
            .with_context(|| format!(
                "Wikidata Query Service rate limited (Retry-After: {retry_after}); cannot wait automatically; rerun after the indicated delay"
            ))?;
        return Err(RateLimited(Duration::from_secs(seconds.max(1))).into());
    }
    let reply: Value = response
        .error_for_status()?
        .json()
        .context("WDQS JSON response")?;
    lookup.parse(&reply).context("Wikidata Query Service reply")
}

fn save_batch(
    db: &mut Connection,
    answers: &Answers,
    summary: &mut Summary,
    generation: Option<i64>,
    verbose: bool,
) -> Result<()> {
    let tx = db.transaction()?;
    for (inchikey, answer) in answers {
        summary.attempted += 1;
        let Ok(answer) = answer else {
            summary.refused += 1;
            continue;
        };
        let (status, entities) = match answer {
            Answer::Matched(chemical) => ("matched", std::slice::from_ref(chemical)),
            Answer::Ambiguous(chemicals) => ("ambiguous", chemicals.as_slice()),
            Answer::NotFound => ("not_found", [].as_slice()),
        };
        let inchikey = inchikey.as_str();
        tx.execute(
            "INSERT INTO chemical_lookups(inchikey,status) VALUES(?1,?2)
             ON CONFLICT(inchikey) DO UPDATE SET status=excluded.status,
                checked_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')",
            params![inchikey, status],
        )?;
        tx.execute(
            "DELETE FROM chemical_entities WHERE inchikey=?1",
            [inchikey],
        )?;
        for entity in entities {
            let qid = entity.qid.to_string();
            tx.execute(
                "INSERT INTO chemical_entities(inchikey,wikidata_qid,name) VALUES(?1,?2,?3)",
                params![inchikey, qid, entity.label],
            )?;
            for cid in &entity.pubchem_cids {
                tx.execute(
                    "INSERT INTO chemical_pubchem_ids(inchikey,wikidata_qid,pubchem_cid) VALUES(?1,?2,?3)",
                    params![inchikey, qid, cid.to_string()],
                )?;
            }
        }
        if let Some(generation) = generation {
            tx.execute(
                "INSERT INTO chemical_index_lookup_versions(inchikey,generation) VALUES(?1,?2)
                 ON CONFLICT(inchikey) DO UPDATE SET generation=excluded.generation",
                params![inchikey, generation],
            )?;
        }
        match answer {
            Answer::Matched(_) => summary.matched += 1,
            Answer::NotFound => summary.not_found += 1,
            Answer::Ambiguous(_) => summary.ambiguous += 1,
        }
    }
    tx.commit()?;
    for (inchikey, answer) in answers {
        let entities = match answer {
            Err(refused) => {
                eprintln!("{inchikey}: refused, {refused}: {}", refused.source);
                continue;
            }
            Ok(_) if !verbose => continue,
            Ok(Answer::NotFound) => {
                eprintln!("{inchikey}: not_found");
                continue;
            }
            Ok(Answer::Matched(chemical)) => std::slice::from_ref(chemical),
            Ok(Answer::Ambiguous(chemicals)) => chemicals.as_slice(),
        };
        let status = if entities.len() == 1 { "matched" } else { "ambiguous" };
        for entity in entities {
            let cids: Vec<u64> = entity.pubchem_cids().iter().map(|cid| cid.get()).collect();
            eprintln!(
                "{inchikey}: {status} QID={} name={} PubChem CIDs={cids:?}",
                entity.wikidata_qid(),
                entity.name().unwrap_or("-"),
            );
        }
    }
    Ok(())
}

fn run_batch(
    client: &Client,
    endpoint: &str,
    db: &mut Connection,
    keys: &[InChIKey],
    next_request: &mut Instant,
    summary: &mut Summary,
    verbose: bool,
    progress: &ProgressBar,
) -> Result<()> {
    let mut gateway_failures = 0;
    let mut rate_limits = 0;
    loop {
        if endpoint == WDQS {
            thread::sleep(next_request.saturating_duration_since(Instant::now()));
        }
        let result = lookup_batch(client, endpoint, keys);
        *next_request = Instant::now() + Duration::from_secs(1);
        match result {
            Ok(answers) => {
                save_batch(db, &answers, summary, None, verbose)?;
                progress.inc(keys.len() as u64);
                return Ok(());
            }
            Err(error) => {
                if let Some(rate) = error.downcast_ref::<RateLimited>() {
                    rate_limits += 1;
                    if rate_limits > 3 {
                        return Err(error).context("Wikidata remained rate limited after three waits; earlier batches are saved");
                    }
                    eprintln!(
                        "Wikidata rate limited; waiting {} seconds before retrying this batch ({rate_limits}/3)",
                        rate.0.as_secs()
                    );
                    thread::sleep(rate.0);
                    continue;
                }
                if error
                    .downcast_ref::<reqwest::Error>()
                    .is_some_and(|cause| cause.status() == Some(reqwest::StatusCode::BAD_GATEWAY))
                {
                    if keys.len() > 1 {
                        let middle = keys.len() / 2;
                        eprintln!(
                            "Wikidata returned HTTP 502 for {} distinct InChIKeys; splitting into {} and {}",
                            keys.len(),
                            middle,
                            keys.len() - middle
                        );
                        run_batch(
                            client,
                            endpoint,
                            db,
                            &keys[..middle],
                            next_request,
                            summary,
                            verbose,
                            progress,
                        )?;
                        return run_batch(
                            client,
                            endpoint,
                            db,
                            &keys[middle..],
                            next_request,
                            summary,
                            verbose,
                            progress,
                        );
                    }
                    gateway_failures += 1;
                    if gateway_failures < 3 {
                        eprintln!("Wikidata returned HTTP 502 for {}; retrying", keys[0]);
                        continue;
                    }
                    return Err(error).with_context(|| format!(
                        "Wikidata returned HTTP 502 three times for {}; earlier batches are saved",
                        keys[0]
                    ));
                }
                return Err(error);
            }
        }
    }
}

fn enrich_at(options: &EnrichOptions, endpoint: &str) -> Result<Summary> {
    ensure!(
        (1..=100).contains(&options.batch_size),
        "--batch-size must be 1..=100"
    );
    let mut db = Connection::open_with_flags(&options.database, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .with_context(|| {
            format!(
                "open existing flock database {}",
                options.database.display()
            )
        })?;
    db.busy_timeout(Duration::from_secs(30))?;
    db.pragma_update(None, "foreign_keys", "ON")?;
    require_annotations(&db)?;
    db.execute_batch(SCHEMA)?;
    let mut summary = Summary::default();
    let shared = options.index.as_ref().map(|path| {
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("open shared Wikidata chemical index {} read-only", path.display()))
    }).transpose()?;
    let generation = index::generation(shared.as_ref().unwrap_or(&db))?;
    ensure!(options.index.is_none() || generation.is_some(),
        "shared Wikidata chemical index has no complete snapshot: {}", options.index.as_ref().unwrap().display());
    let keys = pending_keys(&db, options, &mut summary, generation)?;
    if keys.is_empty() {
        return Ok(summary);
    }
    if let Some(generation) = generation {
        for batch in keys.chunks(options.batch_size) {
            let answers = index::lookup(shared.as_ref().unwrap_or(&db), batch)?;
            save_batch(&mut db, &answers, &mut summary, Some(generation), options.verbose)?;
        }
        return Ok(summary);
    }
    let client = Client::builder()
        .user_agent("cunaguaro/0.1 (https://github.com/oolonek/cunaguaro; chemical metadata lookup)")
        .timeout(Duration::from_secs(60))
        .build()?;
    let progress = ProgressBar::new(keys.len() as u64);
    progress.set_style(ProgressStyle::with_template(
        "{spinner:.cyan} [{elapsed_precise}] [{bar:32.cyan/blue}] {pos}/{len} InChIKeys",
    )?);
    let mut next_request = Instant::now();
    for batch in keys.chunks(options.batch_size) {
        run_batch(
            &client,
            endpoint,
            &mut db,
            batch,
            &mut next_request,
            &mut summary,
            options.verbose,
            &progress,
        )?;
    }
    progress.finish_and_clear();
    Ok(summary)
}
