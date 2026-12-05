//! 便签的持久化层：`notes.json` 的原子读写、备份、损坏恢复与 CRUD。
//!
//! 正文不进 `config.json`（ADR-011 的配置只放设置）：便签是用户数据，量大、
//! 变化频繁，独立文件才不会让每次自动保存都重写整份配置。
//!
//! 写入沿用 `transfer/history.rs` 的「临时文件 + rename」：写一半断电时旧文件
//! 仍然完整。写前把上一版复制成 `notes.json.bak`，解析失败时先回退到它。

use std::collections::hash_map::RandomState;
use std::fs;
use std::hash::BuildHasher;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// 便签条数上限。超过后新建返回错误，不静默淘汰旧便签。
pub const MAX_NOTES: usize = 500;
/// 标题最多 200 个字符（Unicode 标量），超出截断。
pub const MAX_TITLE_CHARS: usize = 200;
/// 单条正文上限 64 KiB。
pub const MAX_BODY_BYTES: usize = 64 * 1024;
/// 整份 `notes.json` 的软上限 8 MiB。
pub const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// 便签窗口的最小逻辑尺寸；几何夹取与窗口 builder 共用。
pub const MIN_W: u32 = 240;
pub const MIN_H: u32 = 160;
/// 上限只防坏数据把窗口撑到不可操作，不是产品限制。
const MAX_W: u32 = 10000;
const MAX_H: u32 = 10000;

const DEFAULT_W: u32 = 320;
const DEFAULT_H: u32 = 260;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Note {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub body: String,
    pub created_ms: u64,
    pub updated_ms: u64,
    #[serde(default)]
    pub pinned: bool,
    /// 逻辑坐标（允许负值：多显示器在主屏左侧 / 上方）。
    #[serde(default)]
    pub x: i32,
    #[serde(default)]
    pub y: i32,
    /// 用户是否显式设置过位置。新便签为 false，首次打开按屏幕右侧居中；
    /// 老配置缺字段时为 true，保留原有坐标。
    #[serde(default = "default_positioned")]
    pub positioned: bool,
    #[serde(default = "default_w")]
    pub w: u32,
    #[serde(default = "default_h")]
    pub h: u32,
    /// 退出时窗口是否开着，用于启动恢复。
    #[serde(default)]
    pub window_open: bool,
}

fn default_w() -> u32 {
    DEFAULT_W
}

fn default_h() -> u32 {
    DEFAULT_H
}

fn default_positioned() -> bool {
    true
}

impl Note {
    /// 热键复用的判定：标题和正文都只有空白。
    pub fn is_blank(&self) -> bool {
        self.title.trim().is_empty() && self.body.trim().is_empty()
    }
}

/// 列表接口只返回元数据 + 120 字预览：便签正文可能有 64 KB，全塞进 IPC 会让
/// 工具箱列表又慢又占内存。
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct NoteMeta {
    pub id: String,
    pub title: String,
    pub preview: String,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub pinned: bool,
    pub window_open: bool,
}

impl NoteMeta {
    fn from_note(n: &Note) -> Self {
        Self {
            id: n.id.clone(),
            title: n.title.clone(),
            preview: n.body.trim().chars().take(120).collect(),
            created_ms: n.created_ms,
            updated_ms: n.updated_ms,
            pinned: n.pinned,
            window_open: n.window_open,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
struct NotesFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    notes: Vec<Note>,
}

fn default_version() -> u32 {
    1
}

/// 进程内单例。所有写命令都过同一把锁，避免两个窗口同时保存时互相覆盖。
pub struct NoteStore {
    path: PathBuf,
    notes: Vec<Note>,
    /// 非空表示本次启动读取时发生过恢复 / 损坏，状态栏要显示给用户。
    warning: String,
}

static STORE: LazyLock<Mutex<NoteStore>> =
    LazyLock::new(|| Mutex::new(NoteStore::load_from(&default_path())));

pub fn default_path() -> PathBuf {
    crate::config::data_dir().join("notes.json")
}

fn lock() -> std::sync::MutexGuard<'static, NoteStore> {
    STORE.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 保证 `updated_ms` 严格递增，避免同一毫秒内的两次保存排序打架。
fn next_ms(previous: u64) -> u64 {
    now_ms().max(previous.saturating_add(1))
}

fn base36(mut n: u64) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".to_string();
    }
    let mut out = Vec::new();
    while n > 0 {
        out.push(DIGITS[(n % 36) as usize]);
        n /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

fn gen_id(taken: impl Fn(&str) -> bool) -> String {
    let ms = now_ms();
    let mut attempt = 0u64;
    loop {
        let r = RandomState::new().hash_one((ms, attempt));
        let suffix = format!("{:0>4}", base36(r % 1_679_616)); // 36^4
        let id = format!("n{}{}", base36(ms), &suffix[suffix.len().saturating_sub(4)..]);
        if !taken(&id) {
            return id;
        }
        attempt += 1;
    }
}

/// 从正文推导标签标题：取第一句话（遇到换行或句末标点截断），最多 60 字。
fn derive_title(body: &str) -> String {
    const STOPS: [char; 8] = ['\n', '\r', '。', '！', '？', '!', '?', ';'];
    let mut out = String::new();
    for c in body.trim().chars() {
        if STOPS.contains(&c) {
            break;
        }
        out.push(c);
        if out.chars().count() >= 60 {
            break;
        }
    }
    truncate_title(out.trim())
}

fn truncate_title(title: &str) -> String {
    if title.chars().count() <= MAX_TITLE_CHARS {
        return title.to_string();
    }
    title.chars().take(MAX_TITLE_CHARS).collect()
}

fn clamp_geometry(x: i32, y: i32, w: u32, h: u32) -> (i32, i32, u32, u32) {
    (x, y, w.clamp(MIN_W, MAX_W), h.clamp(MIN_H, MAX_H))
}

fn corrupt_name(path: &Path) -> PathBuf {
    let ms = now_ms();
    path.with_file_name(format!("notes.json.corrupt-{ms}"))
}

fn bak_path(path: &Path) -> PathBuf {
    path.with_file_name("notes.json.bak")
}

fn parse_notes(bytes: &[u8]) -> Result<Vec<Note>, serde_json::Error> {
    let file: NotesFile = serde_json::from_slice(bytes)?;
    Ok(file.notes)
}

impl NoteStore {
    /// 从指定路径加载；测试与生产共用这一条路径。
    pub fn load_from(path: &Path) -> Self {
        let mut warning = String::new();
        if !path.exists() {
            return Self {
                path: path.to_path_buf(),
                notes: Vec::new(),
                warning,
            };
        }
        let over_size = fs::metadata(path)
            .map(|m| m.len() > MAX_FILE_BYTES)
            .unwrap_or(false);
        if over_size {
            let _ = fs::rename(path, corrupt_name(path));
            return Self {
                path: path.to_path_buf(),
                notes: Vec::new(),
                warning: crate::i18n::t_or(
                    "error.notes.fileTooLarge",
                    "便签文件超过 8 MiB，已另存为损坏备份并以空列表启动",
                ),
            };
        }
        match fs::read(path).ok().map(|b| parse_notes(&b)) {
            Some(Ok(notes)) => Self {
                path: path.to_path_buf(),
                notes: sanitize_loaded(notes),
                warning,
            },
            Some(Err(_)) => {
                // 主文件坏了：先把坏文件改名留证，再尝试从 .bak 恢复。
                // 不先改名的话，下一次保存会把坏文件复制成 .bak，把好备份也毁掉。
                let _ = fs::rename(path, corrupt_name(path));
                if let Some(Ok(notes)) = fs::read(bak_path(path)).ok().map(|b| parse_notes(&b)) {
                    warning = crate::i18n::t_or(
                        "error.notes.recoveredFromBackup",
                        "便签文件损坏，已从备份恢复",
                    );
                    Self {
                        path: path.to_path_buf(),
                        notes: sanitize_loaded(notes),
                        warning,
                    }
                } else {
                    warning = crate::i18n::t_or(
                        "error.notes.recoveredEmpty",
                        "便签文件损坏且备份不可用，已以空列表启动；原文件已另存",
                    );
                    Self {
                        path: path.to_path_buf(),
                        notes: Vec::new(),
                        warning,
                    }
                }
            }
            None => Self {
                path: path.to_path_buf(),
                notes: Vec::new(),
                warning: crate::i18n::t_or(
                    "error.notes.readFailed",
                    "便签文件读取失败，已以空列表启动",
                ),
            },
        }
    }

    pub fn warning(&self) -> &str {
        &self.warning
    }

    fn find(&self, id: &str) -> Option<&Note> {
        self.notes.iter().find(|n| n.id == id)
    }

    fn find_mut(&mut self, id: &str) -> Option<&mut Note> {
        self.notes.iter_mut().find(|n| n.id == id)
    }

    pub fn list(&self, query: Option<&str>) -> Vec<NoteMeta> {
        let query = query.map(|q| q.trim().to_lowercase()).unwrap_or_default();
        let mut rows: Vec<&Note> = self
            .notes
            .iter()
            .filter(|n| {
                query.is_empty()
                    || n.title.to_lowercase().contains(&query)
                    || n.body.to_lowercase().contains(&query)
            })
            .collect();
        rows.sort_by(|a, b| {
            b.updated_ms
                .cmp(&a.updated_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
        rows.into_iter().map(NoteMeta::from_note).collect()
    }

    pub fn get(&self, id: &str) -> Option<Note> {
        self.find(id).cloned()
    }

    #[allow(dead_code)] // N1 热键复用空便签时启用
    pub fn find_blank(&self) -> Option<&Note> {
        self.notes.iter().find(|n| n.is_blank())
    }

    pub fn new_note(&mut self) -> Result<Note, String> {
        if self.notes.len() >= MAX_NOTES {
            return Err(crate::i18n::t_or(
                "error.notes.tooMany",
                "便签数量已达上限（500 条），请先删除一些",
            ));
        }
        let ms = now_ms();
        let id = gen_id(|id| self.find(id).is_some());
        let note = Note {
            id,
            title: String::new(),
            body: String::new(),
            created_ms: ms,
            updated_ms: ms,
            pinned: false,
            x: 0,
            y: 0,
            positioned: false,
            w: DEFAULT_W,
            h: DEFAULT_H,
            window_open: false,
        };
        self.notes.push(note.clone());
        self.save()?;
        Ok(note)
    }

    pub fn save_note(&mut self, id: &str, title: &str, body: &str) -> Result<u64, String> {
        if body.len() > MAX_BODY_BYTES {
            return Err(crate::i18n::t_or(
                "error.notes.bodyTooLarge",
                "便签正文超过 64 KiB，未能保存",
            ));
        }
        let title = if title.trim().is_empty() {
            derive_title(body)
        } else {
            truncate_title(title)
        };
        let previous = self.find(id).map(|n| n.updated_ms).ok_or_else(not_found)?;
        let ms = next_ms(previous);
        let note = self.find_mut(id).ok_or_else(not_found)?;
        note.title = title;
        note.body = body.to_string();
        note.updated_ms = ms;
        self.save()?;
        Ok(ms)
    }

    pub fn set_geometry(&mut self, id: &str, x: i32, y: i32, w: u32, h: u32) -> Result<(), String> {
        let (x, y, w, h) = clamp_geometry(x, y, w, h);
        let note = self.find_mut(id).ok_or_else(not_found)?;
        note.x = x;
        note.y = y;
        note.w = w;
        note.h = h;
        note.positioned = true;
        self.save()
    }

    /// 单窗口标签页：只把当前活动便签标记为 opened，其余全部 false。
    pub fn set_active(&mut self, id: &str) -> Result<(), String> {
        let mut found = false;
        for note in &mut self.notes {
            let active = note.id == id;
            found |= active;
            note.window_open = active;
        }
        if !found {
            return Err(not_found());
        }
        self.save()
    }

    pub fn clear_window_open(&mut self) -> Result<(), String> {
        for note in &mut self.notes {
            note.window_open = false;
        }
        self.save()
    }

    pub fn delete(&mut self, id: &str) -> Result<bool, String> {
        let before = self.notes.len();
        self.notes.retain(|n| n.id != id);
        if self.notes.len() == before {
            return Ok(false);
        }
        self.save()?;
        Ok(true)
    }

    /// 清空前把全部便签复制到 `notes-trash-<ms>.json`，只保留最近 5 份。
    pub fn clear(&mut self) -> Result<u32, String> {
        let count = self.notes.len() as u32;
        if count == 0 {
            return Ok(0);
        }
        let dir = self.path.parent().unwrap_or_else(|| Path::new("."));
        let trash = dir.join(format!("notes-trash-{}.json", now_ms()));
        let text = serde_json::to_string_pretty(&NotesFile {
            version: default_version(),
            notes: self.notes.clone(),
        })
        .map_err(|e| crate::i18n::t_or("error.notes.saveFailed", "便签保存失败：%{detail}")
            .replace("%{detail}", &e.to_string()))?;
        fs::write(&trash, text.as_bytes()).map_err(|e| {
            crate::i18n::t_or("error.notes.saveFailed", "便签保存失败：%{detail}")
                .replace("%{detail}", &e.to_string())
        })?;
        prune_trash(dir, 5);
        self.notes.clear();
        self.save()?;
        Ok(count)
    }

    pub fn total(&self) -> usize {
        self.notes.len()
    }

    /// 启动恢复用：按更新时间倒序取 window_open 的便签。
    #[allow(dead_code)] // N1 启动恢复时启用
    pub fn restore_candidates(&self) -> Vec<Note> {
        let mut rows: Vec<Note> = self
            .notes
            .iter()
            .filter(|n| n.window_open)
            .cloned()
            .collect();
        rows.sort_by_key(|a| std::cmp::Reverse(a.updated_ms));
        rows
    }

    fn save(&mut self) -> Result<(), String> {
        save_to(&self.path, &self.notes)
    }
}

fn not_found() -> String {
    crate::i18n::t_or("error.notes.notFound", "便签不存在")
}

fn sanitize_loaded(notes: Vec<Note>) -> Vec<Note> {
    notes
        .into_iter()
        .map(|mut n| {
            let (x, y, w, h) = clamp_geometry(n.x, n.y, n.w, n.h);
            n.x = x;
            n.y = y;
            n.w = w;
            n.h = h;
            n.title = truncate_title(&n.title);
            n
        })
        .collect()
}

fn prune_trash(dir: &Path, keep: usize) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut trashes: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("notes-trash-") && n.ends_with(".json"))
                .unwrap_or(false)
        })
        .collect();
    trashes.sort();
    while trashes.len() > keep {
        let old = trashes.remove(0);
        let _ = fs::remove_file(old);
    }
}

/// 原子写：`.tmp` + rename；写前把上一版复制成 `.bak`。
///
/// 空白便签只存在于内存：用户还没输入任何内容时不要落盘，避免每次打开
/// 热键都往 `notes.json` 里堆空记录。
fn save_to(path: &Path, notes: &[Note]) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| save_error(&e))?;
    }
    let kept: Vec<Note> = notes.iter().filter(|n| !n.is_blank()).cloned().collect();
    let text = serde_json::to_string_pretty(&NotesFile {
        version: default_version(),
        notes: kept,
    })
    .map_err(|e| save_error(&e))?;
    if text.len() as u64 > MAX_FILE_BYTES {
        return Err(crate::i18n::t_or(
            "error.notes.fileTooLargeOnSave",
            "便签总量超过 8 MiB，未能保存；请删除一些便签",
        ));
    }
    if path.exists() {
        let _ = fs::copy(path, bak_path(path));
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, text.as_bytes()).map_err(|e| save_error(&e))?;
    if let Err(e) = atomic_replace(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(save_error(&e));
    }
    Ok(())
}

/// Windows 上刚写完的临时文件偶尔被杀软短暂占用，`rename` 会报 sharing
/// violation；重试几次再退回复制。复制不是原子的，但总比把用户内容丢掉好。
fn atomic_replace(tmp: &Path, path: &Path) -> std::io::Result<()> {
    let mut last = None;
    for attempt in 0..4u64 {
        match fs::rename(tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last = Some(e);
                std::thread::sleep(Duration::from_millis(20 * (attempt + 1)));
            }
        }
    }
    match fs::copy(tmp, path) {
        Ok(_) => {
            let _ = fs::remove_file(tmp);
            Ok(())
        }
        Err(e) => Err(last.unwrap_or(e)),
    }
}

fn save_error(e: impl std::fmt::Display) -> String {
    crate::i18n::t_or("error.notes.saveFailed", "便签保存失败：%{detail}")
        .replace("%{detail}", &e.to_string())
}

// ---------- 命令层入口（全局单例） ----------

pub fn list(query: Option<String>) -> Vec<NoteMeta> {
    lock().list(query.as_deref())
}

pub fn get(id: &str) -> Result<Note, String> {
    lock().get(id).ok_or_else(not_found)
}

pub fn new_note() -> Result<Note, String> {
    lock().new_note()
}

#[allow(dead_code)] // N1 热键复用空便签时启用
pub fn find_blank() -> Option<Note> {
    lock().find_blank().cloned()
}

pub fn save_note(id: &str, title: &str, body: &str) -> Result<u64, String> {
    lock().save_note(id, title, body)
}

pub fn set_geometry(id: &str, x: i32, y: i32, w: u32, h: u32) -> Result<(), String> {
    lock().set_geometry(id, x, y, w, h)
}

pub fn set_active(id: &str) -> Result<(), String> {
    lock().set_active(id)
}

pub fn clear_window_open() -> Result<(), String> {
    lock().clear_window_open()
}

pub fn delete(id: &str) -> Result<bool, String> {
    lock().delete(id)
}

pub fn clear() -> Result<u32, String> {
    lock().clear()
}

pub fn total() -> usize {
    lock().total()
}

#[allow(dead_code)] // N1 启动恢复时启用
pub fn restore_candidates() -> Vec<Note> {
    lock().restore_candidates()
}

pub fn warning() -> String {
    lock().warning().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static SEQ: AtomicU32 = AtomicU32::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::SeqCst);
            let dir = std::env::temp_dir().join(format!(
                "vexto-notes-{tag}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> PathBuf {
            self.0.join("notes.json")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn missing_file_starts_empty_without_warning() {
        let dir = TempDir::new("missing");
        let store = NoteStore::load_from(&dir.path());
        assert!(store.notes.is_empty());
        assert!(store.warning().is_empty());
    }

    #[test]
    fn corrupt_primary_recovers_from_backup() {
        let dir = TempDir::new("bak");
        let path = dir.path();
        fs::write(&path, b"{not json").unwrap();
        let good = Note {
            id: "n1".into(),
            title: "from-bak".into(),
            body: "body".into(),
            created_ms: 1,
            updated_ms: 2,
            pinned: false,
            x: 0,
            y: 0,
            positioned: true,
            w: 320,
            h: 260,
            window_open: false,
        };
        fs::write(
            bak_path(&path),
            serde_json::to_vec(&NotesFile {
                version: 1,
                notes: vec![good],
            })
            .unwrap(),
        )
        .unwrap();
        let store = NoteStore::load_from(&path);
        assert_eq!(store.notes.len(), 1);
        assert_eq!(store.notes[0].title, "from-bak");
        assert!(!store.warning().is_empty());
        // 坏文件被留证，且好备份没有被覆盖
        assert!(!path.exists());
        let corrupt = fs::read_dir(&dir.0)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("notes.json.corrupt-"));
        assert!(corrupt);
        assert!(bak_path(&path).exists());
    }

    #[test]
    fn both_corrupt_starts_empty_and_quarantines() {
        let dir = TempDir::new("corrupt");
        let path = dir.path();
        fs::write(&path, b"garbage").unwrap();
        fs::write(bak_path(&path), b"also garbage").unwrap();
        let store = NoteStore::load_from(&path);
        assert!(store.notes.is_empty());
        assert!(!store.warning().is_empty());
        assert!(!path.exists());
    }

    #[test]
    fn crud_roundtrip_and_updated_ms_monotonic() {
        let dir = TempDir::new("crud");
        let mut store = NoteStore::load_from(&dir.path());
        let note = store.new_note().unwrap();
        let id = note.id.clone();
        let first = store.save_note(&id, "t", "hello").unwrap();
        let second = store.save_note(&id, "t2", "hello2").unwrap();
        assert!(second > first, "updated_ms 必须严格递增");
        store.set_geometry(&id, -100, 20, 10, 10).unwrap();
        let got = store.get(&id).unwrap();
        assert_eq!((got.x, got.y, got.w, got.h), (-100, 20, MIN_W, MIN_H));
        assert!(store.delete(&id).unwrap());
        assert!(!store.delete(&id).unwrap());
    }

    #[test]
    fn note_limit_is_enforced() {
        let dir = TempDir::new("limit");
        let mut store = NoteStore::load_from(&dir.path());
        for _ in 0..MAX_NOTES {
            store.new_note().unwrap();
        }
        let err = store.new_note().unwrap_err();
        assert!(err.contains("500"));
    }

    #[test]
    fn body_over_64kib_is_rejected() {
        let dir = TempDir::new("body");
        let mut store = NoteStore::load_from(&dir.path());
        let id = store.new_note().unwrap().id;
        let body = "x".repeat(MAX_BODY_BYTES + 1);
        let err = store.save_note(&id, "", &body).unwrap_err();
        assert!(err.contains("64"));
    }

    #[test]
    fn title_is_truncated_to_200_chars() {
        let dir = TempDir::new("title");
        let mut store = NoteStore::load_from(&dir.path());
        let id = store.new_note().unwrap().id;
        let title: String = "字".repeat(250);
        store.save_note(&id, &title, "").unwrap();
        assert_eq!(store.get(&id).unwrap().title.chars().count(), 200);
    }

    #[test]
    fn atomic_write_leaves_no_tmp_and_creates_bak() {
        let dir = TempDir::new("atomic");
        let mut store = NoteStore::load_from(&dir.path());
        let id = store.new_note().unwrap().id;
        store.save_note(&id, "a", "1").unwrap();
        store.save_note(&id, "b", "2").unwrap();
        assert!(dir.path().exists());
        assert!(bak_path(&dir.path()).exists());
        assert!(!dir.path().with_extension("json.tmp").exists());
        // 重新加载得到最后一次内容
        let again = NoteStore::load_from(&dir.path());
        assert_eq!(again.get(&id).unwrap().title, "b");
    }

    #[test]
    fn clear_writes_trash_and_keeps_recent_five() {
        let dir = TempDir::new("clear");
        let mut store = NoteStore::load_from(&dir.path());
        for i in 0..6 {
            let id = store.new_note().unwrap().id;
            store.save_note(&id, &format!("n{i}"), "body").unwrap();
            assert_eq!(store.clear().unwrap(), 1);
        }
        let trashes: Vec<_> = fs::read_dir(&dir.0)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("notes-trash-"))
            .collect();
        assert_eq!(trashes.len(), 5, "只保留最近 5 份备份");
        assert!(store.notes.is_empty());
    }

    #[test]
    fn list_filters_and_sorts_by_updated() {
        let dir = TempDir::new("list");
        let mut store = NoteStore::load_from(&dir.path());
        let a = store.new_note().unwrap().id;
        let b = store.new_note().unwrap().id;
        store.save_note(&a, "alpha", "first").unwrap();
        store.save_note(&b, "beta", "second").unwrap();
        let rows = store.list(Some("alpha"));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, a);
        let all = store.list(None);
        assert_eq!(all.len(), 2);
        assert!(all[0].updated_ms >= all[1].updated_ms, "最近更新的在前");
    }

    #[test]
    fn preview_is_capped_and_body_not_exposed_in_list() {
        let dir = TempDir::new("preview");
        let mut store = NoteStore::load_from(&dir.path());
        let id = store.new_note().unwrap().id;
        let body = "字".repeat(300);
        store.save_note(&id, "", &body).unwrap();
        let row = &store.list(None)[0];
        assert_eq!(row.preview.chars().count(), 120);
        assert!(row.preview.chars().all(|c| c == '字'));
    }

    #[test]
    fn query_matches_title_and_body_case_insensitively() {
        let dir = TempDir::new("query");
        let mut store = NoteStore::load_from(&dir.path());
        let id = store.new_note().unwrap().id;
        store.save_note(&id, "Groceries", "Buy MILK").unwrap();
        assert_eq!(store.list(Some("milk")).len(), 1);
        assert_eq!(store.list(Some("grocer")).len(), 1);
        assert_eq!(store.list(Some("missing")).len(), 0);
    }

    #[test]
    fn clear_backs_up_notes_and_empty_clear_is_noop() {
        let dir = TempDir::new("clear-backup");
        let mut store = NoteStore::load_from(&dir.path());
        assert_eq!(store.clear().unwrap(), 0);
        let id = store.new_note().unwrap().id;
        store.save_note(&id, "keepme", "backup-body").unwrap();
        assert_eq!(store.clear().unwrap(), 1);
        let trash = fs::read_dir(&dir.0)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.file_name().unwrap().to_string_lossy().starts_with("notes-trash-"))
            .expect("清空前必须留下备份");
        let text = fs::read_to_string(trash).unwrap();
        assert!(text.contains("keepme"));
        assert!(text.contains("backup-body"));
    }

    #[test]
    fn blank_note_detection_ignores_whitespace() {
        let dir = TempDir::new("blank");
        let mut store = NoteStore::load_from(&dir.path());
        let id = store.new_note().unwrap().id;
        assert!(store.find_blank().is_some());
        store.save_note(&id, "  ", " \n ").unwrap();
        assert!(store.find_blank().is_some());
        store.save_note(&id, "x", "").unwrap();
        assert!(store.find_blank().is_none());
    }

    #[test]
    fn title_is_derived_from_first_sentence_of_body() {
        let dir = TempDir::new("derive");
        let mut store = NoteStore::load_from(&dir.path());
        let id = store.new_note().unwrap().id;
        store
            .save_note(&id, "", "买牛奶。顺便买鸡蛋\n还有面包")
            .unwrap();
        assert_eq!(store.get(&id).unwrap().title, "买牛奶");
        store.save_note(&id, "", "first line\nsecond").unwrap();
        assert_eq!(store.get(&id).unwrap().title, "first line");
        store.save_note(&id, "", "   ").unwrap();
        assert_eq!(store.get(&id).unwrap().title, "");
    }

    #[test]
    fn blank_notes_live_in_memory_but_are_not_persisted() {
        let dir = TempDir::new("blank-save");
        let mut store = NoteStore::load_from(&dir.path());
        let id = store.new_note().unwrap().id;
        // 新建即写盘，但空白便签被过滤掉。
        let reloaded = NoteStore::load_from(&dir.path());
        assert!(reloaded.notes.is_empty());
        store.save_note(&id, "", "有内容了").unwrap();
        let reloaded = NoteStore::load_from(&dir.path());
        assert_eq!(reloaded.notes.len(), 1);
        assert_eq!(reloaded.notes[0].title, "有内容了");
    }
}
