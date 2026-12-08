use crate::{client::Post, config::safe_id};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashSet, VecDeque},
    fs::{self, OpenOptions},
    io,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Position {
    pub create_at: i64,
    pub post_id: String,
}
pub fn load(path: &Path) -> Option<Position> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}
pub fn save(path: &Path, post: &Post) -> io::Result<()> {
    // Lock the shared state inode across the read/compare/write sequence. std's
    // portable file lock also prevents two server processes moving it backwards.
    fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    lock.lock()?;
    if load(path).is_some_and(|p| p.create_at >= post.create_at) {
        return Ok(());
    }
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(
        &temp,
        serde_json::to_vec(&Position {
            create_at: post.create_at,
            post_id: post.id.clone(),
        })?,
    )?;
    fs::rename(temp, path)
}
#[derive(Default)]
pub struct Delivered {
    ids: HashSet<String>,
    order: VecDeque<String>,
}
impl Delivered {
    pub fn insert(&mut self, id: &str) -> bool {
        if !self.ids.insert(id.into()) {
            return false;
        }
        self.order.push_back(id.into());
        if self.order.len() > 500 {
            self.ids.remove(&self.order.pop_front().unwrap());
        }
        true
    }
}
pub fn claim(dir: &Path, id: &str) -> io::Result<bool> {
    if !safe_id(id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid post id",
        ));
    }
    fs::create_dir_all(dir)?;
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join(id))
    {
        Ok(_) => {
            prune(dir);
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e),
    }
}
fn prune(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    entries.sort();
    let excess = entries.len().saturating_sub(500);
    for (_, path) in entries.into_iter().take(excess) {
        let _ = fs::remove_file(path);
    }
}
