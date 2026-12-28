//! The download library: torrents handed to qBittorrent, their status (from *verified* pieces), and
//! piece-aware reading of files that may still be downloading.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use bytes::Bytes;
use futures_util::Stream;
use serde_json::{json, Map, Value};

use crate::qbit::Qbit;
use crate::torrent::{parse_layout, Layout};
use crate::util::{base_name, file_ext, now_ms};

pub const VIDEO_EXT: &[&str] = &[".mp4", ".m4v", ".mkv", ".webm", ".mov", ".avi", ".ts", ".m2ts", ".wmv"];
pub const SUB_EXT: &[&str] = &[".srt", ".vtt"];
const TAG: &str = "filelist-cinema";
const CHUNK: u64 = 1024 * 1024;
const PIECE_DONE: u64 = 2;

pub struct Library {
    pub qbit: Arc<Qbit>,
    download_dir: PathBuf,
    torrent_dir: PathBuf,
    library_file: PathBuf,
    layouts: RwLock<HashMap<String, Layout>>,
    entries: RwLock<Map<String, Value>>,
    pub checking_count: AtomicUsize,
    /// Downloads this app stopped because a video is playing (hashes), saved so they restart even after a crash.
    held: StdMutex<HashSet<String>>,
    held_file: PathBuf,
}

/// A file inside a torrent, as needed for streaming.
#[derive(Clone)]
pub struct TorrentFile {
    pub id: String,
    pub hash: String,
    pub name: String, // qBittorrent's relative path
    pub size: u64,
    pub offset: Option<u64>,
    pub piece_length: u64,
}

fn is_checking(state: &str) -> bool {
    let s = state.to_ascii_lowercase();
    s.contains("checking") || s.contains("moving")
}

impl Library {
    pub fn new(qbit: Arc<Qbit>, download_dir: PathBuf, data_dir: &Path) -> Library {
        let torrent_dir = data_dir.join("torrents");
        let _ = std::fs::create_dir_all(&torrent_dir);
        let _ = std::fs::create_dir_all(&download_dir);
        let library_file = data_dir.join("library.json");
        let held_file = data_dir.join("held.json");
        let held: HashSet<String> = std::fs::read_to_string(&held_file)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let entries: Map<String, Value> = std::fs::read_to_string(&library_file)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let mut layouts = HashMap::new();
        for id in entries.keys() {
            if let Ok(bytes) = std::fs::read(torrent_dir.join(format!("{id}.torrent"))) {
                if let Ok(layout) = parse_layout(&bytes) {
                    layouts.insert(id.clone(), layout);
                }
            }
        }
        Library {
            qbit,
            download_dir,
            torrent_dir,
            library_file,
            layouts: RwLock::new(layouts),
            entries: RwLock::new(entries),
            checking_count: AtomicUsize::new(0),
            held: StdMutex::new(held),
            held_file,
        }
    }

    fn torrent_path(&self, id: &str) -> PathBuf {
        self.torrent_dir.join(format!("{id}.torrent"))
    }

    fn save(&self) {
        let json = serde_json::to_string_pretty(&*self.entries.read().unwrap()).unwrap_or_default();
        let _ = std::fs::write(&self.library_file, json);
    }

    pub fn has(&self, id: &str) -> bool {
        self.entries.read().unwrap().contains_key(id)
    }

    pub fn entry(&self, id: &str) -> Option<Value> {
        self.entries.read().unwrap().get(id).cloned()
    }

    pub fn layout(&self, id: &str) -> Option<Layout> {
        self.layouts.read().unwrap().get(id).cloned()
    }

    /// Re-add library torrents that qBittorrent no longer knows about; make sure the download order is right.
    pub async fn restore(&self) -> Result<()> {
        let layouts: Vec<(String, Layout)> = self.layouts.read().unwrap().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let hashes: Vec<String> = layouts.iter().map(|(_, l)| l.hash.clone()).collect();
        let infos = self.qbit.infos(&hashes).await?;
        for (id, layout) in layouts {
            match infos.iter().find(|i| i["hash"] == layout.hash.as_str()) {
                Some(info) => self.ensure_download_order(info).await?,
                None => {
                    let bytes = std::fs::read(self.torrent_path(&id))?;
                    self.send(&id, &bytes).await?;
                }
            }
        }
        Ok(())
    }

    pub async fn add(&self, id: &str, bytes: &[u8], name: &str, imdb: Option<String>, poster: Option<String>) -> Result<()> {
        if self.has(id) {
            return Ok(());
        }
        let layout = parse_layout(bytes)?;
        self.send(id, bytes).await?;
        std::fs::write(self.torrent_path(id), bytes)?;
        self.layouts.write().unwrap().insert(id.to_string(), layout);
        self.entries.write().unwrap().insert(
            id.to_string(),
            json!({ "id": id, "name": name, "imdb": imdb, "poster": poster, "addedAt": now_ms() }),
        );
        self.save();
        Ok(())
    }

    async fn send(&self, id: &str, bytes: &[u8]) -> Result<()> {
        let hash = parse_layout(bytes)?.hash;
        let fields = vec![
            ("savepath".to_string(), self.download_dir.to_string_lossy().into_owned()),
            ("tags".to_string(), TAG.to_string()),
            ("sequentialDownload".to_string(), "false".to_string()),
            ("firstLastPiecePrio".to_string(), "false".to_string()),
        ];
        self.qbit.add_torrent(bytes, &format!("{id}.torrent"), fields).await?;
        // qBittorrent answers "Fails." for duplicates, so confirm by hash instead of trusting the response text
        let mut info = None;
        for _ in 0..10 {
            info = self.qbit.infos(&[hash.clone()]).await?.into_iter().next();
            if info.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        let info = info.ok_or_else(|| anyhow!("qBittorrent did not accept the torrent"))?;
        self.ensure_download_order(&info).await?;
        // subtitles are tiny: fetch them first
        self.qbit.forget(&hash);
        let subs: Vec<String> = self
            .qbit
            .files(&hash)
            .await?
            .iter()
            .filter(|f| SUB_EXT.contains(&file_ext(f["name"].as_str().unwrap_or("")).as_str()))
            .filter_map(|f| f["index"].as_u64().map(|i| i.to_string()))
            .collect();
        if !subs.is_empty() {
            let _ = self.qbit.post("torrents/filePrio", &[("hash", &hash), ("id", &subs.join("|")), ("priority", "7")]).await;
        }
        Ok(())
    }

    /// Movies play only once fully downloaded, so qBittorrent fetches rarest pieces first (faster, kinder to the
    /// swarm) rather than in order. The add flags aren't always honoured, and older torrents were added sequential.
    async fn ensure_download_order(&self, info: &Value) -> Result<()> {
        let hash = info["hash"].as_str().unwrap_or_default();
        if info["seq_dl"] == json!(true) {
            self.qbit.post("torrents/toggleSequentialDownload", &[("hashes", hash)]).await?;
        }
        if info["f_l_piece_prio"] == json!(true) {
            self.qbit.post("torrents/toggleFirstLastPiecePrio", &[("hashes", hash)]).await?;
        }
        Ok(())
    }

    pub async fn remove(&self, id: &str, delete_files: bool) -> Result<()> {
        if let Some(layout) = self.layout(id) {
            self.qbit
                .post("torrents/delete", &[("hashes", &layout.hash), ("deleteFiles", if delete_files { "true" } else { "false" })])
                .await?;
            self.qbit.forget(&layout.hash);
        }
        self.layouts.write().unwrap().remove(id);
        self.entries.write().unwrap().remove(id);
        self.save();
        let _ = std::fs::remove_file(self.torrent_path(id));
        Ok(())
    }

    /// While a video plays, stop the library's unfinished downloads so playback has the disk and the network to
    /// itself; afterwards start exactly those again (torrents the user stopped themselves stay stopped).
    /// Returns whether anything changed.
    pub async fn hold_downloads(&self, hold: bool) -> Result<bool> {
        if !hold {
            let held: Vec<String> = self.held.lock().unwrap().iter().cloned().collect();
            if held.is_empty() {
                return Ok(false);
            }
            self.qbit.start(&held).await?;
            self.held.lock().unwrap().clear();
            self.save_held();
            println!("[qbit] no video playing: downloads resumed");
            return Ok(true);
        }
        let hashes: Vec<String> = {
            let entries = self.entries.read().unwrap();
            self.layouts
                .read()
                .unwrap()
                .iter()
                .filter(|(id, _)| entries.get(*id).is_some_and(|e| e["done"] != json!(true)))
                .map(|(_, l)| l.hash.clone())
                .collect()
        };
        if hashes.is_empty() {
            return Ok(false); // everything is downloaded
        }
        let infos = self.qbit.infos(&hashes).await?;
        let to_stop: Vec<String> = {
            let held = self.held.lock().unwrap();
            infos
                .iter()
                .filter(|i| {
                    let state = i["state"].as_str().unwrap_or("");
                    let stopped = state.starts_with("paused") || state.starts_with("stopped");
                    i["progress"].as_f64().unwrap_or(0.0) < 1.0 && !stopped && !is_checking(state) && state != "error"
                })
                .filter_map(|i| i["hash"].as_str().map(String::from))
                .filter(|h| !held.contains(h))
                .collect()
        };
        if to_stop.is_empty() {
            return Ok(false);
        }
        // remember first: if stopping half-works, they still get started again later
        self.held.lock().unwrap().extend(to_stop.iter().cloned());
        self.save_held();
        self.qbit.stop(&to_stop).await?;
        for h in &to_stop {
            self.qbit.forget(h);
        }
        println!("[qbit] a video is playing: {} download(s) stopped until playback ends", to_stop.len());
        Ok(true)
    }

    fn save_held(&self) {
        let held: Vec<String> = self.held.lock().unwrap().iter().cloned().collect();
        if held.is_empty() {
            let _ = std::fs::remove_file(&self.held_file);
        } else {
            let _ = std::fs::write(&self.held_file, serde_json::to_string(&held).unwrap_or_default());
        }
    }

    pub async fn list(&self) -> Vec<Value> {
        let ids: Vec<(String, String)> = {
            let layouts = self.layouts.read().unwrap();
            self.entries.read().unwrap().keys().filter_map(|id| layouts.get(id).map(|l| (id.clone(), l.hash.clone()))).collect()
        };
        // finished downloads come from library.json; only the others need qBittorrent
        let mut out = Vec::new();
        let mut pending = Vec::new();
        for (id, hash) in ids {
            match self.completed(&id) {
                Some(entry) if completed_files_exist(&entry).await => out.push(completed_status(entry)),
                Some(_) => {
                    eprintln!("[library] {id}: the downloaded files are gone from disk, asking qBittorrent again");
                    self.forget_completed(&id);
                    pending.push((id, hash));
                }
                None => pending.push((id, hash)),
            }
        }
        if !pending.is_empty() {
            let hashes: Vec<String> = pending.iter().map(|(_, h)| h.clone()).collect();
            let (infos, error) = match self.qbit.infos(&hashes).await {
                Ok(i) => (i, None),
                Err(e) => (vec![], Some(format!("{e:#}"))),
            };
            self.checking_count
                .store(infos.iter().filter(|i| is_checking(i["state"].as_str().unwrap_or(""))).count(), Ordering::Relaxed);
            // ask qBittorrent about all torrents at once: one slow answer shouldn't delay the others
            let statuses = pending.iter().map(|(id, hash)| {
                let info = infos.iter().find(|i| i["hash"] == hash.as_str());
                self.status(id, info, error.as_deref())
            });
            for status in futures_util::future::join_all(statuses).await {
                if status["done"] == json!(true) && status["checking"] != json!(true) {
                    let info = infos.iter().find(|i| i["hash"] == status["hash"]);
                    if let Some(info) = info {
                        self.record_completed(&status, info).await;
                    }
                }
                out.push(status);
            }
        } else {
            self.checking_count.store(0, Ordering::Relaxed);
        }
        out.sort_by_key(|d| std::cmp::Reverse(d["addedAt"].as_u64().unwrap_or(0)));
        out
    }

    // ---------- finished downloads, remembered in library.json ----------

    /// The library entry of a finished download (its files and where they are on disk), if it is one.
    fn completed(&self, id: &str) -> Option<Value> {
        self.entry(id).filter(|e| e["done"] == json!(true))
    }

    /// Save a just-finished download: from now on its status and files come from library.json.
    async fn record_completed(&self, status: &Value, info: &Value) {
        let Some(id) = status["id"].as_str() else { return };
        let on_disk = |files: &Value| {
            let files = files.as_array().cloned().unwrap_or_default();
            async move {
                let mut out = Vec::new();
                for mut f in files {
                    if f["progress"].as_f64().unwrap_or(0.0) < 1.0 {
                        continue; // not wanted (skipped in qBittorrent)
                    }
                    let Some(disk) = resolve_disk_path(info, f["path"].as_str().unwrap_or("")).await else { continue };
                    if disk.extension().is_some_and(|e| e == "!qB") {
                        continue;
                    }
                    f["disk"] = json!(disk.to_string_lossy());
                    out.push(f);
                }
                out
            }
        };
        let videos = on_disk(&status["videos"]).await;
        let subtitles = on_disk(&status["subtitles"]).await;
        if videos.is_empty() {
            return; // nothing playable found on disk: keep asking qBittorrent
        }
        if let Some(entry) = self.entries.write().unwrap().get_mut(id).and_then(Value::as_object_mut) {
            entry.extend([
                ("done".into(), json!(true)),
                ("completedAt".into(), json!(now_ms())),
                ("name".into(), status["name"].clone()),
                ("length".into(), status["length"].clone()),
                ("videos".into(), json!(videos)),
                ("subtitles".into(), json!(subtitles)),
            ]);
        }
        self.save();
        println!("[library] {id}: download finished, saved to library.json");
    }

    fn forget_completed(&self, id: &str) {
        if let Some(entry) = self.entries.write().unwrap().get_mut(id).and_then(Value::as_object_mut) {
            for key in ["done", "completedAt", "length", "videos", "subtitles"] {
                entry.remove(key);
            }
        }
        self.save();
    }

    /// One of a finished download's files (only that file is copied, not the whole entry).
    fn find_completed_file(&self, id: &str, wanted: impl Fn(&Value) -> bool) -> Option<Value> {
        let entries = self.entries.read().unwrap();
        let entry = entries.get(id).filter(|e| e["done"] == json!(true))?;
        ["videos", "subtitles"].iter().filter_map(|k| entry[*k].as_array()).flatten().find(|f| wanted(f)).cloned()
    }

    /// A file of a finished download, by its index in the torrent.
    fn completed_file(&self, id: &str, index: u64) -> Option<Value> {
        self.find_completed_file(id, |f| f["index"].as_u64() == Some(index))
    }

    /// Where a finished download's file is on disk (by its path inside the torrent).
    fn completed_disk(&self, id: &str, name: &str) -> Option<PathBuf> {
        self.find_completed_file(id, |f| f["path"] == name).and_then(|f| f["disk"].as_str().map(PathBuf::from))
    }

    /// The library as known from library.json, before qBittorrent has answered (shown instantly at startup).
    pub fn placeholders(&self) -> Vec<Value> {
        let mut out: Vec<Value> = self
            .entries
            .read()
            .unwrap()
            .values()
            .map(|e| {
                if e["done"] == json!(true) {
                    return completed_status(e.clone());
                }
                let mut v = e.clone();
                if let Some(obj) = v.as_object_mut() {
                    obj.extend([
                        ("connecting".into(), json!(true)),
                        ("ready".into(), json!(false)),
                        ("progress".into(), json!(0)),
                        ("done".into(), json!(false)),
                        ("peers".into(), json!(0)),
                        ("videos".into(), json!([])),
                        ("subtitles".into(), json!([])),
                    ]);
                }
                v
            })
            .collect();
        out.sort_by_key(|d| std::cmp::Reverse(d["addedAt"].as_u64().unwrap_or(0)));
        out
    }

    async fn status(&self, id: &str, info: Option<&Value>, error: Option<&str>) -> Value {
        let mut base = self.entry(id).unwrap_or_else(|| json!({ "id": id }));
        let obj = base.as_object_mut().expect("library entry is an object");
        let Some(info) = info else {
            obj.extend([
                ("ready".into(), json!(false)),
                ("progress".into(), json!(0)),
                ("done".into(), json!(false)),
                ("peers".into(), json!(0)),
                ("videos".into(), json!([])),
                ("subtitles".into(), json!([])),
                ("error".into(), json!(error.unwrap_or("Not found in qBittorrent"))),
            ]);
            return base;
        };
        let hash = info["hash"].as_str().unwrap_or_default();
        let raw = self.qbit.files(hash).await.unwrap_or_default();
        let files: Vec<Value> = raw
            .iter()
            .map(|f| {
                let path = f["name"].as_str().unwrap_or("");
                json!({
                    "index": f["index"], "name": base_name(path), "path": path, "length": f["size"],
                    "progress": f["progress"], "ext": file_ext(path),
                })
            })
            .collect();
        // Progress from the files' *verified* pieces. qBittorrent's torrent-level progress also counts data that
        // was received but not yet written/hash-checked, so it can claim 100% while the movie is unusable.
        let wanted: Vec<&Value> = raw.iter().filter(|f| f["priority"].as_u64().unwrap_or(1) > 0).collect();
        let wanted_size: f64 = wanted.iter().map(|f| f["size"].as_f64().unwrap_or(0.0)).sum();
        let progress = if wanted_size > 0.0 {
            wanted.iter().map(|f| f["size"].as_f64().unwrap_or(0.0) * f["progress"].as_f64().unwrap_or(0.0)).sum::<f64>() / wanted_size
        } else {
            info["progress"].as_f64().unwrap_or(0.0)
        };
        let done = progress >= 1.0;
        let state = info["state"].as_str().unwrap_or("");
        let checking = is_checking(state);
        let held = self.held.lock().unwrap().contains(hash);
        let peers = info["num_seeds"].as_u64().unwrap_or(0) + info["num_leechs"].as_u64().unwrap_or(0);
        let mut problem: Option<String> = None;
        if state.contains("error") || state == "missingFiles" {
            problem = Some(format!("qBittorrent: {state}"));
        } else if held {
            // stopped on purpose while a video plays: no peers or speed is expected
        } else if !done && !checking && info["progress"].as_f64().unwrap_or(0.0) >= 0.999 && info["dlspeed"].as_u64() == Some(0) {
            problem = Some(
                "qBittorrent received all the data but has not written/verified it (its disk writer is stuck). Restart qBittorrent; if that does not help, use \"Force recheck\" on this torrent.".into(),
            );
        } else if !done && peers == 0 {
            problem = self.tracker_message(hash).await;
        }
        let eta = info["eta"].as_u64().unwrap_or(0);
        let mut videos: Vec<Value> = files
            .iter()
            .filter(|f| {
                let ext = f["ext"].as_str().unwrap_or("");
                let path = f["path"].as_str().unwrap_or("").to_lowercase();
                VIDEO_EXT.contains(&ext) && !path.split(|c: char| !c.is_alphanumeric()).any(|w| w == "sample")
            })
            .cloned()
            .collect();
        if videos.len() >= 3 {
            // a season pack: episodes in order
            videos.sort_by_key(|v| v["path"].as_str().unwrap_or("").to_lowercase());
        } else {
            // a movie (+ maybe an extra): the feature first
            videos.sort_by_key(|v| std::cmp::Reverse(v["length"].as_u64().unwrap_or(0)));
        }
        let subtitles: Vec<Value> =
            files.iter().filter(|f| SUB_EXT.contains(&f["ext"].as_str().unwrap_or(""))).cloned().collect();
        obj.extend([
            ("hash".into(), json!(hash)),
            ("name".into(), info["name"].clone()),
            ("ready".into(), json!(!files.is_empty())),
            ("state".into(), json!(state)),
            ("progress".into(), json!(progress)),
            ("done".into(), json!(done)),
            ("checking".into(), json!(checking)),
            ("held".into(), json!(held)),
            ("checkProgress".into(), if checking { info["progress"].clone() } else { Value::Null }),
            ("downloaded".into(), info["downloaded"].clone()),
            ("length".into(), info["size"].clone()),
            ("downloadSpeed".into(), info["dlspeed"].clone()),
            ("uploadSpeed".into(), info["upspeed"].clone()),
            ("uploaded".into(), info["uploaded"].clone()),
            ("ratio".into(), info["ratio"].clone()),
            ("peers".into(), json!(peers)),
            ("timeRemaining".into(), if eta > 0 && eta < 8_640_000 { json!(eta * 1000) } else { Value::Null }),
            ("error".into(), json!(problem)),
            ("videos".into(), json!(videos)),
            ("subtitles".into(), json!(subtitles)),
        ]);
        base
    }

    /// Surface tracker complaints such as "client not whitelisted" or "unregistered torrent".
    async fn tracker_message(&self, hash: &str) -> Option<String> {
        let trackers = self.qbit.trackers(hash).await.ok()?;
        trackers
            .iter()
            .find(|t| {
                let url = t["url"].as_str().unwrap_or("");
                (url.starts_with("http") || url.starts_with("udp:")) && !t["msg"].as_str().unwrap_or("").is_empty()
            })
            .and_then(|t| t["msg"].as_str().map(str::to_string))
    }

    // ---------- files & streaming ----------

    pub async fn file(&self, id: &str, index: u64) -> Option<TorrentFile> {
        let layout = self.layout(id)?;
        let (name, size) = match self.completed_file(id, index) {
            Some(f) => (f["path"].as_str()?.to_string(), f["length"].as_u64().unwrap_or(0)),
            None => {
                let files = self.qbit.files(&layout.hash).await.ok()?;
                let f = files.iter().find(|f| f["index"].as_u64() == Some(index))?;
                (f["name"].as_str()?.to_string(), f["size"].as_u64().unwrap_or(0))
            }
        };
        Some(TorrentFile {
            id: id.to_string(),
            offset: layout.offsets.get(&name).copied(),
            hash: layout.hash.clone(),
            size,
            piece_length: layout.piece_length,
            name,
        })
    }

    /// Path on disk of a fully downloaded *and verified* file, or None.
    pub async fn local_path(&self, id: &str, index: u64) -> Option<PathBuf> {
        if let Some(f) = self.completed_file(id, index) {
            let disk = PathBuf::from(f["disk"].as_str()?);
            return tokio::fs::metadata(&disk).await.is_ok().then_some(disk);
        }
        let file = self.file(id, index).await?;
        let info = self.qbit.info(&file.hash).await.ok()??;
        // while qBittorrent (re)checks a torrent, the file progress it reports is not trustworthy
        if is_checking(info["state"].as_str().unwrap_or("")) {
            return None;
        }
        let files = self.qbit.files(&file.hash).await.ok()?;
        let progress = files.iter().find(|f| f["index"].as_u64() == Some(index))?["progress"].as_f64()?;
        if progress < 1.0 {
            return None;
        }
        resolve_disk_path(&info, &file.name).await
    }

    /// Wait until qBittorrent has verified every piece covering [start, end] of the file.
    async fn wait_for_range(&self, file: &TorrentFile, start: u64, end: u64) -> Result<Value> {
        loop {
            let info = self.qbit.info(&file.hash).await?.ok_or_else(|| anyhow!("Torrent was removed"))?;
            if is_checking(info["state"].as_str().unwrap_or("")) {
                tokio::time::sleep(Duration::from_secs(2)).await; // being verified: nothing can be trusted yet
                continue;
            }
            let files = self.qbit.files(&file.hash).await?;
            let progress = files.iter().find(|f| f["name"] == file.name.as_str()).and_then(|f| f["progress"].as_f64());
            if progress.is_some_and(|p| p >= 1.0) {
                return Ok(info);
            }
            if let Some(offset) = file.offset {
                let first = (offset + start) / file.piece_length;
                let last = (offset + end) / file.piece_length;
                let states = self.qbit.piece_states(&file.hash).await?;
                let ready = (first..=last).all(|p| states.get(p as usize).and_then(Value::as_u64) == Some(PIECE_DONE));
                if ready {
                    return Ok(info);
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// Bytes [start, end] of a file, read as soon as the pieces are verified. Dropping the stream (viewer gone)
    /// stops everything and closes the file.
    pub fn read_range(self: Arc<Self>, file: TorrentFile, start: u64, end: u64) -> impl Stream<Item = std::io::Result<Bytes>> + Send {
        struct State {
            lib: Arc<Library>,
            file: TorrentFile,
            pos: u64,
            end: u64,
            handle: Option<std::fs::File>,
            /// The download is finished: no need to check the pieces of every chunk
            complete: bool,
        }
        let state = State { lib: self, file, pos: start, end, handle: None, complete: false };
        futures_util::stream::unfold(state, |mut s| async move {
            if s.pos > s.end {
                return None;
            }
            let chunk_end = s.end.min(s.pos + CHUNK - 1);
            let result: Result<Bytes> = async {
                // finished downloads: the path saved in library.json, no need to ask qBittorrent
                let mut info = None;
                let mut completed = None;
                if !s.complete {
                    completed = s.lib.completed_disk(&s.file.id, &s.file.name);
                    s.complete = completed.is_some();
                    if !s.complete {
                        info = Some(s.lib.wait_for_range(&s.file, s.pos, chunk_end).await?);
                    }
                }
                let path = match (&s.handle, completed, &info) {
                    (Some(_), ..) => None,
                    (None, Some(path), _) => Some(path),
                    (None, None, Some(info)) => Some(
                        resolve_disk_path(info, &s.file.name)
                            .await
                            .with_context(|| format!("File not found on disk yet: {}", s.file.name))?,
                    ),
                    (None, None, None) => unreachable!("info is fetched when the file is not finished"),
                };
                // plain blocking reads into the buffer that is sent: no second copy and no zeroing first
                let (handle, pos, len) = (s.handle.take(), s.pos, chunk_end - s.pos + 1);
                let (handle, buf) = tokio::task::spawn_blocking(move || -> std::io::Result<_> {
                    let mut f = match (handle, path) {
                        (Some(f), _) => f,
                        (None, path) => {
                            let mut f = std::fs::File::open(path.unwrap_or_default())?;
                            f.seek(SeekFrom::Start(pos))?;
                            f
                        }
                    };
                    let mut buf = Vec::with_capacity(len as usize);
                    (&mut f).take(len).read_to_end(&mut buf)?;
                    Ok((f, buf))
                })
                .await??;
                s.handle = Some(handle);
                if buf.is_empty() {
                    return Err(anyhow!("Unexpected end of file"));
                }
                Ok(Bytes::from(buf))
            }
            .await;
            match result {
                Ok(bytes) => {
                    s.pos += bytes.len() as u64;
                    Some((Ok(bytes), s))
                }
                Err(err) => {
                    eprintln!("[stream {}] {err:#}", s.file.id);
                    s.pos = s.end + 1; // end the stream after reporting the error
                    Some((Err(std::io::Error::other(format!("{err:#}"))), s))
                }
            }
        })
    }
}

/// Status of a finished download, straight from its library.json entry.
fn completed_status(mut entry: Value) -> Value {
    if let Some(obj) = entry.as_object_mut() {
        obj.extend([
            ("ready".into(), json!(true)),
            ("state".into(), json!("downloaded")),
            ("progress".into(), json!(1)),
            ("done".into(), json!(true)),
            ("checking".into(), json!(false)),
            ("held".into(), json!(false)),
            ("peers".into(), json!(0)),
            ("error".into(), Value::Null),
        ]);
    }
    entry
}

/// The finished download's main video is still where it was saved (a cheap check, no reading).
async fn completed_files_exist(entry: &Value) -> bool {
    match entry["videos"][0]["disk"].as_str() {
        Some(disk) => tokio::fs::metadata(disk).await.is_ok(),
        None => false,
    }
}

async fn resolve_disk_path(info: &Value, name: &str) -> Option<PathBuf> {
    for dir in [info["save_path"].as_str(), info["download_path"].as_str()].into_iter().flatten().filter(|d| !d.is_empty()) {
        for candidate in [name.to_string(), format!("{name}.!qB")] {
            let path = Path::new(dir).join(candidate);
            if tokio::fs::metadata(&path).await.is_ok() {
                return Some(path);
            }
        }
    }
    None
}
