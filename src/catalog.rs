//! Local catalog of FileList titles (data/catalog.json), so the home rows don't cost FileList page views.
//!
//! FileList allows only so many page views per hour, and every home row used to be a live browse page (again after
//! every 15 minutes or restart). Now a background task keeps a local copy of the newest titles:
//! - **Fill:** once, the newest `FILL_PAGES` browse pages (50 titles each) of every video category, at most one
//!   page a minute. Page 0 of every category comes first, so all rows are served locally after the first round.
//! - **Sync:** every 15 minutes, the newest uploads across all video categories; new titles are added. Usually one
//!   page; more only while pages keep bringing titles not seen before.
//!
//! Titles seen in live results (searches) are added too. The task pauses while a video plays and waits out
//! FileList's hourly block.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use serde::Deserialize;

use crate::filelist::{is_wanted, normalize_cats, Movie, Page, VIDEO_CATEGORIES};
use crate::AppState;

/// Browse pages kept per category by the first fill (50 titles a page).
const FILL_PAGES: u32 = 4;
/// Pause between fill pages: well under FileList's hourly page limit, leaving room for searches and downloads.
const FILL_GAP: Duration = Duration::from_secs(60);
/// How often to look for new uploads.
const SYNC_EVERY: Duration = Duration::from_secs(15 * 60);
/// At most this many pages per sync (only if each page still brings titles not seen before).
const SYNC_MAX_PAGES: u32 = 5;
/// After an error (FileList blocked the account, network down…).
const RETRY_AFTER: Duration = Duration::from_secs(10 * 60);
/// Titles per page served to the UI.
pub const PAGE_SIZE: usize = 50;
/// Older titles beyond this many per category are dropped, so the file doesn't grow forever.
const KEEP_PER_CATEGORY: usize = 1000;

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stored {
    /// Fill progress: category id → browse pages fetched (`FILL_PAGES` = done)
    #[serde(default)]
    filled: HashMap<u32, u32>,
    /// When the last sync finished (ms since the epoch)
    #[serde(default)]
    synced_at: u64,
    #[serde(default)]
    movies: Vec<Movie>,
}

pub struct Catalog {
    path: PathBuf,
    data: Mutex<Data>,
}

struct Data {
    filled: HashMap<u32, u32>,
    synced_at: u64,
    movies: HashMap<String, Movie>,
}

/// Newest first: FileList ids grow with every upload.
fn id_num(m: &Movie) -> u64 {
    m.id.parse().unwrap_or(0)
}

impl Catalog {
    pub fn load(path: PathBuf) -> Catalog {
        let stored: Stored = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let movies = stored.movies.into_iter().map(|m| (m.id.clone(), m)).collect();
        Catalog { path, data: Mutex::new(Data { filled: stored.filled, synced_at: stored.synced_at, movies }) }
    }

    /// Add new titles and refresh known ones (seeders change). Returns how many were new.
    pub fn upsert(&self, items: &[Movie]) -> usize {
        let mut data = self.data.lock().unwrap();
        let mut new = 0;
        for m in items.iter().filter(|m| !m.id.is_empty()) {
            let mut m = m.clone();
            m.downloaded = false; // per request, from the library
            if data.movies.insert(m.id.clone(), m).is_none() {
                new += 1;
            }
        }
        new
    }

    /// Every one of these categories has had at least its newest page fetched, so the catalog can answer for them.
    pub fn covers(&self, cats: &[u32]) -> bool {
        let data = self.data.lock().unwrap();
        normalize_cats(cats).iter().all(|c| data.filled.get(c).copied().unwrap_or(0) > 0)
    }

    /// A page of the newest titles in these categories.
    pub fn page(&self, page: u32, cats: &[u32]) -> Page {
        let wanted = normalize_cats(cats);
        let data = self.data.lock().unwrap();
        let mut items: Vec<&Movie> = data.movies.values().filter(|m| is_wanted(m, &wanted)).collect();
        items.sort_by_key(|m| std::cmp::Reverse(id_num(m)));
        let start = page as usize * PAGE_SIZE;
        let has_more = items.len() > start + PAGE_SIZE;
        Page { items: items.into_iter().skip(start).take(PAGE_SIZE).cloned().collect(), has_more }
    }

    /// Titles whose name contains every word of the query (or with this IMDb id): the fallback when FileList can't
    /// be searched right now.
    pub fn search(&self, query: &str, cats: &[u32]) -> Page {
        let wanted = normalize_cats(cats);
        let words: Vec<String> = query.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_string).collect();
        let data = self.data.lock().unwrap();
        let mut items: Vec<Movie> = data
            .movies
            .values()
            .filter(|m| is_wanted(m, &wanted))
            .filter(|m| {
                let name = m.name.to_lowercase();
                m.imdb.as_deref().is_some_and(|i| i.eq_ignore_ascii_case(query.trim())) || (!words.is_empty() && words.iter().all(|w| name.contains(w.as_str())))
            })
            .cloned()
            .collect();
        items.sort_by_key(|m| std::cmp::Reverse(id_num(m)));
        items.truncate(PAGE_SIZE * 4);
        Page { items, has_more: false }
    }

    /// The next category to fill and its page: the shallowest category first, so every row gets its newest page
    /// before any gets older ones.
    fn next_fill(&self) -> Option<(u32, u32)> {
        let data = self.data.lock().unwrap();
        VIDEO_CATEGORIES
            .iter()
            .map(|(id, _)| (*id, data.filled.get(id).copied().unwrap_or(0)))
            .filter(|(_, done)| *done < FILL_PAGES)
            .min_by_key(|(_, done)| *done)
    }

    fn mark_filled(&self, cat: u32, pages: u32) {
        self.data.lock().unwrap().filled.insert(cat, pages);
    }

    fn sync_due(&self) -> bool {
        let last = self.data.lock().unwrap().synced_at;
        crate::util::now_ms().saturating_sub(last) >= SYNC_EVERY.as_millis() as u64
    }

    fn mark_synced(&self) {
        self.data.lock().unwrap().synced_at = crate::util::now_ms();
    }

    /// Keeps the newest `KEEP_PER_CATEGORY` titles of each category.
    fn prune(&self) {
        let mut data = self.data.lock().unwrap();
        let mut by_cat: HashMap<String, Vec<u64>> = HashMap::new();
        for m in data.movies.values() {
            let cat = m.category_id.map(|c| c.to_string()).unwrap_or_else(|| m.category.clone());
            by_cat.entry(cat).or_default().push(id_num(m));
        }
        let mut drop = std::collections::HashSet::new();
        for ids in by_cat.values_mut().filter(|ids| ids.len() > KEEP_PER_CATEGORY) {
            ids.sort_unstable_by(|a, b| b.cmp(a));
            drop.extend(ids[KEEP_PER_CATEGORY..].iter().copied());
        }
        if !drop.is_empty() {
            data.movies.retain(|_, m| !drop.contains(&id_num(m)));
        }
    }

    pub fn len(&self) -> usize {
        self.data.lock().unwrap().movies.len()
    }

    pub async fn save(&self) -> Result<()> {
        self.prune();
        let json = {
            let data = self.data.lock().unwrap();
            let mut movies: Vec<&Movie> = data.movies.values().collect();
            movies.sort_by_key(|m| std::cmp::Reverse(id_num(m)));
            serde_json::to_string(&serde_json::json!({ "filled": data.filled, "syncedAt": data.synced_at, "movies": movies }))?
        };
        let tmp = self.path.with_extension("json.tmp");
        tokio::fs::write(&tmp, json).await?;
        tokio::fs::rename(&tmp, &self.path).await?;
        Ok(())
    }
}

/// Keeps the catalog filled and up to date, for as long as the app runs.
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

        let step = if catalog.sync_due() {
            sync_new(&st, &filelist).await.map(|_| FILL_GAP)
        } else if let Some((cat, page)) = catalog.next_fill() {
            filelist.browse(page, "", &[cat]).await.map(|result| {
                let new = catalog.upsert(&result.items);
                // the API has no paging, and a small category may have fewer pages: then it's done
                catalog.mark_filled(cat, if result.has_more { page + 1 } else { FILL_PAGES });
                println!("[catalog] category {cat} page {page}: {new} new ({} titles)", catalog.len());
                FILL_GAP
            })
        } else {
            Ok(Duration::from_secs(60)) // filled; wait for the next sync
        };

        match step {
            Ok(wait) => {
                if let Err(err) = catalog.save().await {
                    eprintln!("[catalog] could not save: {err:#}");
                }
                tokio::time::sleep(wait).await;
            }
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

    #[test]
    fn pages_newest_first_by_category() {
        let c = Catalog::load(std::env::temp_dir().join("flc-catalog-test-missing.json"));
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
        c.mark_filled(4, 1);
        assert!(c.covers(&[4]));
        assert!(!c.covers(&[4, 19]));
    }

    #[test]
    fn keeps_newest_per_category() {
        let c = Catalog::load(std::env::temp_dir().join("flc-catalog-test-missing.json"));
        let items: Vec<Movie> = (1..=(KEEP_PER_CATEGORY as u32 + 5)).map(|i| movie(&i.to_string(), "M", 4)).collect();
        c.upsert(&items);
        c.upsert(&[movie("1", "Other category", 19)]); // replaces id 1 with a category-19 title
        c.prune();
        assert_eq!(c.len(), KEEP_PER_CATEGORY + 1);
        assert_eq!(c.page(0, &[4]).items[0].id, (KEEP_PER_CATEGORY + 5).to_string());
        assert_eq!(c.page(0, &[19]).items.len(), 1);
    }

    #[test]
    fn fills_shallowest_category_first() {
        let c = Catalog::load(std::env::temp_dir().join("flc-catalog-test-missing.json"));
        let first = VIDEO_CATEGORIES[0].0;
        assert_eq!(c.next_fill(), Some((first, 0)));
        c.mark_filled(first, 1);
        assert_eq!(c.next_fill(), Some((VIDEO_CATEGORIES[1].0, 0)));
    }

    #[test]
    fn searches_by_words_and_imdb() {
        let c = Catalog::load(std::env::temp_dir().join("flc-catalog-test-missing.json"));
        let mut dune = movie("5", "Dune.Part.Two.2024.1080p.BluRay", 4);
        dune.imdb = Some("tt15239678".into());
        c.upsert(&[dune, movie("6", "Other.Film.2024", 4)]);
        assert_eq!(c.search("dune two", &[]).items.len(), 1);
        assert_eq!(c.search("tt15239678", &[]).items.len(), 1);
        assert_eq!(c.search("dune three", &[]).items.len(), 0);
    }
}
