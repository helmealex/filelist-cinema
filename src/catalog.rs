//! Local database of FileList titles (data/movies.db, SQLite), so browsing doesn't cost FileList page views.
//!
//! FileList allows only so many page views per hour. Every title the app sees (rows, "All videos", searches) is saved
//! here for good, and the main page is loaded from here. A background task keeps it filled and fresh:
//! - **Fill:** once, the newest `FILL_PAGES` browse pages (50 titles each) of every video category, at most one
//!   page a minute. Page 0 of every category comes first, so all rows are served locally after the first round.
//! - **Sync:** every 15 minutes, the newest uploads across all video categories. Usually one page; more only while
//!   pages keep bringing titles not seen before.
//! - **Recheck:** the newest page of each category every 12 hours, for its seeder counts.
//!
//! The task pauses while a video plays, stays within an hourly budget and waits out FileList's hourly block.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::Deserialize;

use crate::filelist::{is_wanted, normalize_cats, Movie, Page, VIDEO_CATEGORIES};
use crate::util::now_ms;
use crate::AppState;

/// Browse pages fetched per category by the first fill (50 titles a page).
const FILL_PAGES: u32 = 4;
/// Pause between background pages: well under FileList's hourly page limit, leaving room for searches and downloads.
const FILL_GAP: Duration = Duration::from_secs(60);
/// How often to look for new uploads.
const SYNC_EVERY: Duration = Duration::from_secs(15 * 60);
/// At most this many pages per sync (only if each page still brings titles not seen before).
const SYNC_MAX_PAGES: u32 = 5;
/// How often to fetch each category's newest page again.
const RECHECK_EVERY: Duration = Duration::from_secs(12 * 3600);
/// Seeder counts and freeleech older than this are left out rather than shown as if they were current.
const SEEDERS_VALID: Duration = Duration::from_secs(24 * 3600);
/// After an error (FileList blocked the account, network down…).
const RETRY_AFTER: Duration = Duration::from_secs(10 * 60);
/// Titles per page served to the UI.
pub const PAGE_SIZE: usize = 50;

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS movies (
        id INTEGER PRIMARY KEY,           -- FileList's id: grows with every upload
        name TEXT NOT NULL,
        imdb TEXT,
        poster TEXT,
        category TEXT NOT NULL,
        category_id INTEGER NOT NULL,     -- 0: a movie, but in which category isn't known
        size TEXT NOT NULL,
        seeders INTEGER,
        leechers INTEGER,
        added TEXT NOT NULL,
        freeleech INTEGER NOT NULL,
        description TEXT NOT NULL,
        seen_at INTEGER NOT NULL          -- when FileList last showed it (ms since the epoch)
    );
    CREATE INDEX IF NOT EXISTS movies_by_category ON movies (category_id, id);
    -- how far the background fill got, and when the newest page was last fetched
    CREATE TABLE IF NOT EXISTS categories (id INTEGER PRIMARY KEY, pages INTEGER NOT NULL, checked_at INTEGER NOT NULL);
    -- rows (sets of categories) whose newest page was fetched for an open browser before the fill got there
    CREATE TABLE IF NOT EXISTS fetched_rows (categories TEXT PRIMARY KEY);
    CREATE TABLE IF NOT EXISTS sync (id INTEGER PRIMARY KEY CHECK (id = 1), synced_at INTEGER NOT NULL);
";

/// The JSON file older versions kept the titles in; taken over once.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct OldCatalog {
    filled: std::collections::HashMap<u32, u32>,
    synced_at: u64,
    movies: Vec<Movie>,
}

pub struct Catalog {
    db: Mutex<Connection>,
}

/// "4,19": also safe to put into SQL, being numbers.
fn id_list(cats: &[u32]) -> String {
    let mut cats = normalize_cats(cats);
    cats.sort_unstable();
    cats.dedup();
    cats.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
}

fn read_movie(row: &Row) -> rusqlite::Result<Movie> {
    let current = now_ms().saturating_sub(row.get::<_, i64>("seen_at")? as u64) < SEEDERS_VALID.as_millis() as u64;
    // nobody sharing an old title rarely changes, so 0 stays
    let count = |v: Option<i64>| v.filter(|n| current || *n == 0).map(|n| n as u64);
    Ok(Movie {
        id: row.get::<_, i64>("id")?.to_string(),
        name: row.get("name")?,
        imdb: row.get("imdb")?,
        poster: row.get("poster")?,
        category: row.get("category")?,
        category_id: Some(row.get::<_, u32>("category_id")?).filter(|c| *c != 0),
        size: row.get("size")?,
        seeders: count(row.get("seeders")?),
        leechers: count(row.get("leechers")?),
        added: row.get("added")?,
        freeleech: current && row.get("freeleech")?,
        description: row.get("description")?,
        downloaded: false, // per request, from the library
    })
}

fn insert(db: &Connection, m: &Movie, seen_at: u64) -> rusqlite::Result<bool> {
    let Ok(id) = m.id.parse::<i64>() else { return Ok(false) };
    if !is_wanted(m, &normalize_cats(&[])) {
        return Ok(false);
    }
    let category = m.category_id.or_else(|| {
        // FileList's API only gives the name
        VIDEO_CATEGORIES.iter().find(|(_, name)| name.eq_ignore_ascii_case(m.category.trim())).map(|(id, _)| *id)
    });
    let known = db.prepare_cached("SELECT 1 FROM movies WHERE id = ?1")?.exists([id])?;
    db.prepare_cached(
        "INSERT INTO movies (id, name, imdb, poster, category, category_id, size, seeders, leechers, added, freeleech, description, seen_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT (id) DO UPDATE SET
            name = excluded.name, imdb = coalesce(excluded.imdb, imdb), poster = coalesce(excluded.poster, poster),
            category = excluded.category, category_id = excluded.category_id, size = excluded.size,
            seeders = excluded.seeders, leechers = excluded.leechers, added = excluded.added,
            freeleech = excluded.freeleech, description = excluded.description, seen_at = excluded.seen_at",
    )?
    .execute(params![
        id, m.name, m.imdb, m.poster, m.category, category.unwrap_or(0), m.size, m.seeders.map(|n| n as i64),
        m.leechers.map(|n| n as i64), m.added, m.freeleech, m.description, seen_at as i64,
    ])?;
    Ok(!known)
}

fn open(path: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open(path)?;
    // a write-ahead log needs far fewer disk flushes
    db.pragma_update(None, "journal_mode", "WAL")?;
    db.pragma_update(None, "synchronous", "NORMAL")?;
    db.execute_batch(SCHEMA)?;
    Ok(db)
}

/// A failed query must not take the app down: log it and carry on without the result.
fn or_default<T: Default>(result: rusqlite::Result<T>) -> T {
    result.unwrap_or_else(|err| {
        eprintln!("[catalog] database: {err}");
        T::default()
    })
}

impl Catalog {
    pub fn load(data_dir: &Path) -> Catalog {
        let path = data_dir.join("movies.db");
        let db = open(&path)
            .or_else(|err| {
                // keep a damaged file for inspection and start a new one; its titles come back with browsing
                eprintln!("[catalog] {} can't be used ({err}), starting a new one", path.display());
                for suffix in ["", "-wal", "-shm"] {
                    let file = PathBuf::from(format!("{}{suffix}", path.display()));
                    let _ = std::fs::rename(&file, format!("{}{suffix}.damaged", path.display()));
                }
                open(&path)
            })
            .or_else(|err| {
                eprintln!("[catalog] can't save titles in {} ({err}); keeping them in memory", path.display());
                Connection::open_in_memory().and_then(|db| db.execute_batch(SCHEMA).map(|()| db))
            })
            .expect("in-memory database");
        let catalog = Catalog { db: Mutex::new(db) };
        catalog.take_over(&data_dir.join("catalog.json"));
        catalog
    }

    /// Copy the titles from an older version's catalog.json, once.
    fn take_over(&self, file: &Path) {
        let Ok(text) = std::fs::read_to_string(file) else { return };
        let Ok(old) = serde_json::from_str::<OldCatalog>(&text) else { return };
        let mut db = self.db.lock().unwrap();
        let copied = (|| {
            let tx = db.transaction()?;
            for m in &old.movies {
                insert(&tx, m, old.synced_at)?;
            }
            for (cat, pages) in &old.filled {
                tx.execute("INSERT OR IGNORE INTO categories VALUES (?1, ?2, 0)", [cat, pages])?;
            }
            tx.commit()
        })();
        match copied {
            Ok(()) => {
                println!("[catalog] {} titles moved from catalog.json to movies.db", old.movies.len());
                let _ = std::fs::rename(file, file.with_extension("json.old"));
            }
            Err(err) => eprintln!("[catalog] could not read the old catalog.json: {err}"),
        }
    }

    /// Save titles, refreshing known ones (seeders change). Returns how many were new.
    pub fn upsert(&self, items: &[Movie]) -> usize {
        let mut db = self.db.lock().unwrap();
        or_default((|| {
            let tx = db.transaction()?;
            let mut new = 0;
            for m in items {
                new += insert(&tx, m, now_ms())? as usize;
            }
            tx.commit()?;
            Ok(new)
        })())
    }

    /// These categories have had at least their newest page fetched, so the database can answer for them.
    pub fn covers(&self, cats: &[u32]) -> bool {
        let cats = id_list(cats);
        let db = self.db.lock().unwrap();
        or_default((|| {
            if db.prepare_cached("SELECT 1 FROM fetched_rows WHERE categories = ?1")?.exists([&cats])? {
                return Ok(true);
            }
            let filled: i64 =
                db.query_row(&format!("SELECT count(*) FROM categories WHERE pages > 0 AND id IN ({cats})"), [], |r| r.get(0))?;
            Ok(filled as usize == cats.split(',').count())
        })())
    }

    /// The newest page of this row was just fetched: from now on the database answers for it.
    pub fn mark_row(&self, cats: &[u32]) {
        or_default(self.db.lock().unwrap().execute("INSERT OR IGNORE INTO fetched_rows VALUES (?1)", [id_list(cats)]));
    }

    /// A page of the newest titles in these categories.
    pub fn page(&self, page: u32, cats: &[u32]) -> Page {
        let start = page as usize * PAGE_SIZE;
        // one more than a page, to know whether there are more
        let mut items = self.select(cats, "", &[], &format!("LIMIT {} OFFSET {start}", PAGE_SIZE + 1));
        let has_more = items.len() > PAGE_SIZE;
        items.truncate(PAGE_SIZE);
        Page { items, has_more }
    }

    /// Titles whose name contains every word of the query (or with this IMDb id): the fallback when FileList can't
    /// be searched right now.
    pub fn search(&self, query: &str, cats: &[u32]) -> Page {
        let query = query.trim().to_lowercase();
        let words: Vec<String> = query.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(|w| format!("%{w}%")).collect();
        if words.is_empty() {
            return Page { items: vec![], has_more: false };
        }
        let names = vec!["name LIKE ?"; words.len()].join(" AND ");
        let values: Vec<&str> = std::iter::once(query.as_str()).chain(words.iter().map(String::as_str)).collect();
        let items = self.select(cats, &format!("AND (imdb = ? OR ({names}))"), &values, &format!("LIMIT {}", PAGE_SIZE * 4));
        Page { items, has_more: false }
    }

    fn select(&self, cats: &[u32], filter: &str, values: &[&str], limit: &str) -> Vec<Movie> {
        let db = self.db.lock().unwrap();
        let sql = format!("SELECT * FROM movies WHERE category_id IN (0,{}) {filter} ORDER BY id DESC {limit}", id_list(cats));
        or_default((|| db.prepare_cached(&sql)?.query_map(rusqlite::params_from_iter(values), read_movie)?.collect())())
    }

    /// The next page the background task should fetch: the shallowest category first, so every row gets its newest
    /// page before any gets older ones; then the newest page of a category not checked for a while.
    fn next_fetch(&self) -> Option<(u32, u32)> {
        let db = self.db.lock().unwrap();
        let state = |id: u32| -> (u32, u64) {
            or_default(
                db.query_row("SELECT pages, checked_at FROM categories WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64)))
                    .optional(),
            )
            .unwrap_or_default()
        };
        let categories: Vec<(u32, u32, u64)> = VIDEO_CATEGORIES.iter().map(|(id, _)| (*id, state(*id).0, state(*id).1)).collect();
        let fill = categories.iter().filter(|c| c.1 < FILL_PAGES).min_by_key(|c| c.1).map(|c| (c.0, c.1));
        fill.or_else(|| {
            let old = now_ms().saturating_sub(RECHECK_EVERY.as_millis() as u64);
            categories.iter().filter(|c| c.2 < old).min_by_key(|c| c.2).map(|c| (c.0, 0))
        })
    }

    /// Page `page` of a category was fetched (`last`: it has no more pages).
    fn mark_fetched(&self, cat: u32, page: u32, last: bool) {
        let pages = if last { FILL_PAGES } else { page + 1 };
        let checked_at = if page == 0 { now_ms() as i64 } else { 0 };
        or_default(self.db.lock().unwrap().execute(
            "INSERT INTO categories VALUES (?1, ?2, ?3)
             ON CONFLICT (id) DO UPDATE SET pages = max(pages, excluded.pages), checked_at = max(checked_at, excluded.checked_at)",
            params![cat, pages, checked_at],
        ));
    }

    fn sync_due(&self) -> bool {
        let db = self.db.lock().unwrap();
        let last: i64 = or_default(db.query_row("SELECT synced_at FROM sync", [], |r| r.get(0)).optional()).unwrap_or(0);
        now_ms().saturating_sub(last as u64) >= SYNC_EVERY.as_millis() as u64
    }

    fn mark_synced(&self) {
        or_default(self.db.lock().unwrap().execute("INSERT OR REPLACE INTO sync VALUES (1, ?1)", [now_ms() as i64]));
    }

    pub fn len(&self) -> usize {
        or_default(self.db.lock().unwrap().query_row("SELECT count(*) FROM movies", [], |r| r.get::<_, i64>(0))) as usize
    }
}

/// Keeps the database filled and up to date, for as long as the app runs.
pub async fn sync_forever(st: Arc<AppState>) {
    tokio::time::sleep(Duration::from_secs(5)).await; // let the startup work go first
    loop {
        // background work stays out of the way while a video plays
        while st.is_playing() {
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
        let Some(filelist) = st.filelist() else {
            tokio::time::sleep(Duration::from_secs(30)).await; // setup not finished yet
            continue;
        };
        let catalog = &st.catalog;

        let step = if !st.usage.background_allowed() {
            Ok(Duration::from_secs(5 * 60)) // enough requests for this hour
        } else if catalog.sync_due() {
            sync_new(&st, &filelist).await.map(|_| FILL_GAP)
        } else if let Some((cat, page)) = catalog.next_fetch() {
            filelist.browse(page, "", &[cat]).await.map(|result| {
                let new = catalog.upsert(&result.items);
                // the API has no paging, and a small category may have fewer pages: then it's done
                catalog.mark_fetched(cat, page, !result.has_more);
                println!("[catalog] category {cat} page {page}: {new} new ({} titles)", catalog.len());
                FILL_GAP
            })
        } else {
            Ok(Duration::from_secs(60)) // filled; wait for the next sync
        };

        match step {
            Ok(wait) => tokio::time::sleep(wait).await,
            Err(err) => {
                eprintln!("[catalog] {err:#}; trying again in {} minutes", RETRY_AFTER.as_secs() / 60);
                tokio::time::sleep(RETRY_AFTER).await;
            }
        }
    }
}

/// The newest uploads across all video categories, page by page while pages still bring unseen titles.
async fn sync_new(st: &AppState, filelist: &crate::filelist::FileList) -> Result<()> {
    let mut added = 0;
    for page in 0..SYNC_MAX_PAGES {
        let result = filelist.browse(page, "", &[]).await?;
        let new = st.catalog.upsert(&result.items);
        added += new;
        if new == 0 || !result.has_more {
            break;
        }
        tokio::time::sleep(Duration::from_secs(20)).await;
    }
    st.catalog.mark_synced();
    if added > 0 {
        println!("[catalog] {added} new titles ({} in total)", st.catalog.len());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn movie(id: &str, name: &str, cat: u32) -> Movie {
        Movie {
            id: id.into(),
            name: name.into(),
            imdb: None,
            poster: None,
            category: String::new(),
            category_id: Some(cat),
            size: String::new(),
            seeders: None,
            leechers: None,
            added: String::new(),
            freeleech: false,
            description: String::new(),
            downloaded: true,
        }
    }

    fn new_catalog() -> Catalog {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA).unwrap();
        Catalog { db: Mutex::new(db) }
    }

    #[test]
    fn pages_newest_first_by_category() {
        let c = new_catalog();
        assert!(!c.covers(&[4]));
        let items: Vec<Movie> = (1..=120).map(|i| movie(&i.to_string(), &format!("Movie {i}"), if i % 2 == 0 { 4 } else { 19 })).collect();
        assert_eq!(c.upsert(&items), 120);
        assert_eq!(c.upsert(&items[..3]), 0); // known titles are refreshed, not added
        let p0 = c.page(0, &[4]);
        assert_eq!(p0.items.len(), 50);
        assert_eq!(p0.items[0].id, "120");
        assert!(!p0.items[0].downloaded);
        assert!(p0.has_more);
        let p1 = c.page(1, &[4]);
        assert_eq!(p1.items.len(), 10);
        assert!(!p1.has_more);
        c.mark_fetched(4, 0, false);
        assert!(c.covers(&[4]));
        assert!(!c.covers(&[4, 19]));
        c.mark_row(&[19, 4]);
        assert!(c.covers(&[4, 19]));
        assert!(!c.covers(&[19])); // its own newest page may hold titles that the row's page didn't
    }

    #[test]
    fn fills_shallowest_category_first_then_rechecks() {
        let c = new_catalog();
        let first = VIDEO_CATEGORIES[0].0;
        assert_eq!(c.next_fetch(), Some((first, 0)));
        c.mark_fetched(first, 0, false);
        assert_eq!(c.next_fetch(), Some((VIDEO_CATEGORIES[1].0, 0)));
        for (cat, _) in VIDEO_CATEGORIES {
            c.mark_fetched(*cat, 0, true);
        }
        assert_eq!(c.next_fetch(), None);
        c.db.lock().unwrap().execute("UPDATE categories SET checked_at = 1 WHERE id = 24", []).unwrap();
        assert_eq!(c.next_fetch(), Some((24, 0)));
        c.mark_fetched(24, 0, false);
        assert_eq!(c.next_fetch(), None);
    }

    #[test]
    fn old_seeder_counts_are_left_out() {
        let c = new_catalog();
        let mut m = movie("5", "Movie", 4);
        (m.seeders, m.freeleech) = (Some(12), true);
        c.upsert(&[m]);
        assert_eq!(c.page(0, &[4]).items[0].seeders, Some(12));
        c.db.lock().unwrap().execute("UPDATE movies SET seen_at = 1", []).unwrap();
        let old = &c.page(0, &[4]).items[0];
        assert_eq!((old.seeders, old.freeleech), (None, false));
        c.db.lock().unwrap().execute("UPDATE movies SET seeders = 0", []).unwrap();
        assert_eq!(c.page(0, &[4]).items[0].seeders, Some(0));
    }

    #[test]
    fn searches_by_words_and_imdb() {
        let c = new_catalog();
        let mut dune = movie("5", "Dune.Part.Two.2024.1080p.BluRay", 4);
        dune.imdb = Some("tt15239678".into());
        c.upsert(&[dune, movie("6", "Other.Film.2024", 4)]);
        assert_eq!(c.search("dune two", &[]).items.len(), 1);
        assert_eq!(c.search("tt15239678", &[]).items.len(), 1);
        assert_eq!(c.search("dune three", &[]).items.len(), 0);
        assert_eq!(c.search("dune", &[19]).items.len(), 0);
    }

    #[test]
    fn survives_restarts_and_takes_over_the_old_file() {
        let dir = std::env::temp_dir().join(format!("flc-catalog-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let old = serde_json::json!({ "filled": { "4": 4 }, "syncedAt": 5, "movies": [movie("7", "Old", 4)] });
        std::fs::write(dir.join("catalog.json"), old.to_string()).unwrap();
        let c = Catalog::load(&dir);
        assert!(c.covers(&[4]) && !dir.join("catalog.json").exists());
        c.upsert(&[movie("8", "New", 4)]);
        drop(c);
        assert_eq!(Catalog::load(&dir).len(), 2);
        std::fs::write(dir.join("movies.db"), "not a database, but long enough to be one".repeat(50)).unwrap();
        assert_eq!(Catalog::load(&dir).len(), 0);
        let _ = std::fs::remove_dir_all(dir);
    }
}
